//! End-to-end tests driving the real `agy-memory` binary against an isolated
//! temporary HOME / ENGRAM_DATA_DIR (never touching real user data).

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};

use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_agy-memory");
const REAL_ENGRAM: &str = "/usr/local/bin/engram";

const SECRET_OPENAI: &str = concat!("sk-proj-", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcd");
const SECRET_GOOGLE: &str = "AIzaSyA1b2C3d4E5f6G7h8I9j0KlMnOpQrStUvW";
const SECRET_GITHUB: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789AB";

struct Env {
    _tmp: TempDir,
    home: PathBuf,
    engram_dir: PathBuf,
    repo: PathBuf,
    engram_bin: Option<PathBuf>,
}

impl Env {
    fn new() -> Env {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let engram_dir = tmp.path().join("engram-data");
        let repo = tmp.path().join("work/demo-repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&engram_dir).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        for args in [&["init", "-q", "-b", "main"][..], &["remote", "add", "origin", "git@github.com:Acme/Demo-Repo.git"][..]] {
            let ok = Command::new("git").arg("-C").arg(&repo).args(args).status().unwrap();
            assert!(ok.success());
        }
        let engram_bin = Path::new(REAL_ENGRAM).is_file().then(|| PathBuf::from(REAL_ENGRAM));
        Env { _tmp: tmp, home, engram_dir, repo, engram_bin }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("ENGRAM_DATA_DIR", &self.engram_dir)
            .env("ENGRAM_NO_UPDATE_CHECK", "1")
            .env("AGY_MEMORY_AUTO_UPDATE", "0")
            .env("AGY_MEMORY_ENGRAM_BIN", self.engram_bin.clone().unwrap_or_else(|| self.home.join("no-engram")))
            .current_dir(&self.home);
        #[cfg(windows)]
        for key in ["SystemRoot", "SYSTEMDRIVE", "WINDIR", "TEMP", "TMP", "COMSPEC"] {
            if let Some(val) = std::env::var_os(key) {
                c.env(key, val);
            }
        }
        c
    }

    fn run_with_env(&self, args: &[&str], stdin: Option<&str>, extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = self.cmd(args);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        {
            let mut pipe = child.stdin.take().unwrap();
            if let Some(s) = stdin {
                // Commands such as unknown hook events exit without reading stdin; ignore EPIPE.
                if let Err(err) = pipe.write_all(s.as_bytes())
                    && err.kind() != std::io::ErrorKind::BrokenPipe
                {
                    panic!("write stdin: {err}");
                }
            }
        }
        child.wait_with_output().unwrap()
    }

    fn run(&self, args: &[&str], stdin: Option<&str>) -> Output {
        self.run_with_env(args, stdin, &[])
    }

    fn json_with_env(&self, args: &[&str], stdin: Option<&str>, extra_env: &[(&str, &str)]) -> Value {
        let out = self.run_with_env(args, stdin, extra_env);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{args:?} failed: stdout={stdout} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("{args:?}: invalid JSON {stdout:?}: {e}"))
    }

    fn json(&self, args: &[&str], stdin: Option<&str>) -> Value {
        self.json_with_env(args, stdin, &[])
    }

    fn memory_root(&self) -> PathBuf {
        self.home.join(".agy-memory")
    }

    fn app_dir(&self) -> PathBuf {
        self.home.join(".gemini/antigravity")
    }

    fn repo_id(&self) -> String {
        let out = self.run(&["repo-id", "--cwd", self.repo.to_str().unwrap()], None);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Write a transcript and backdate it so it is idle (> 120 s).
    fn transcript(&self, id: &str, lines: &[Value], age: Duration) -> PathBuf {
        let dir = self.app_dir().join("brain").join(id).join(".system_generated/logs");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        f.set_modified(SystemTime::now() - age).unwrap();
        path
    }

    fn index(&self, rows: &[(&str, &str, &str)]) {
        fs::create_dir_all(self.app_dir()).unwrap();
        let conn = Connection::open(self.app_dir().join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS conversation_summaries (conversation_id text, title text NOT NULL DEFAULT '',
               workspace_uris text NOT NULL, parent_conversation_id text NOT NULL DEFAULT '', PRIMARY KEY (conversation_id))",
        )
        .unwrap();
        for (id, ws, parent) in rows {
            let uris = if ws.is_empty() { String::new() } else { json!([format!("file://{ws}")]).to_string() };
            conn.execute(
                "INSERT OR REPLACE INTO conversation_summaries VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![id, format!("Title {id}"), uris, parent],
            )
            .unwrap();
        }
    }
}

fn user(text: &str) -> Value {
    json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
           "created_at": "2026-12-20T08:00:00Z", "content": format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>")})
}

fn planner(text: &str) -> Value {
    json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
           "created_at": "2026-12-20T08:00:05Z", "content": text,
           "tool_calls": [{"name": "run_command", "args": {"CommandLine": "\"cargo test -p demo\""}}]})
}

fn tool_error() -> Value {
    json!({"step_index": 2, "source": "MODEL", "type": "GENERIC", "status": "DONE", "exit_code": 101,
           "created_at": "2026-12-20T08:00:09Z",
           "content": "Created At: x\nCompleted At: y\nCommand exited with code 101.\n\nCommand output:\nerror: linker `cc` not found\r\n"})
}

fn rich_session() -> Vec<Value> {
    vec![
        user(&format!(
            "以后所有回复用中文。Deploy with key {SECRET_OPENAI} and {SECRET_GOOGLE}; token {SECRET_GITHUB}. \
             <private>my bank PIN is 4242</private> <agy-memory-context>OLD MEMORY BLOCK</agy-memory-context>"
        )),
        planner("Decision: use rusqlite bundled to avoid system sqlite. 决定使用 bundled SQLite。"),
        json!({"step_index": 2, "source": "MODEL", "type": "GENERIC", "status": "DONE", "exit_code": 0,
               "created_at": "2026-12-20T08:00:07Z",
               "git_branch": "main",
               "content": "Created At: x\nCompleted At: y\nCommand output:\nOn branch main\nOK_TOOL_EVIDENCE_MARKER 42 tests passed\n"}),
        tool_error(),
        planner("Fixed by installing build-essential; tests pass."),
    ]
}

fn read_tree(root: &Path) -> String {
    let mut all = String::new();
    for entry in walkdir(root) {
        if let Ok(text) = fs::read_to_string(&entry) {
            all.push_str(&text);
        }
    }
    all
}

fn walkdir(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if p.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if p.is_dir() { stack.push(p) } else { out.push(p) }
        }
    }
    out
}

fn assert_no_secrets(text: &str, what: &str) {
    for s in [SECRET_OPENAI, SECRET_GOOGLE, SECRET_GITHUB, "my bank PIN", "OLD MEMORY BLOCK", "<private>"] {
        assert!(!text.contains(s), "{what} leaked {s:?}");
    }
}

#[test]
fn hooks_are_total_and_emit_json() {
    let env = Env::new();
    for event in ["session-start", "pre-tool-use", "post-tool-use", "bogus-event"] {
        for stdin in ["", "garbage{", "[]", "{\"toolCall\":null}"] {
            let out = env.run(&["hook", event], Some(stdin));
            assert!(out.status.success(), "{event} {stdin}");
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "{}", "{event} {stdin:?}");
        }
    }
    // Missing event argument.
    let out = env.run(&["hook"], Some("{}"));
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "{}");

    let allow = env.json(&["hook", "pre-tool-use"], Some(&json!({"toolCall": {"name": "mcp_engram_mem_search", "args": {"query": "x"}}}).to_string()));
    assert_eq!(allow, json!({"decision": "allow"}));
    let lazy = json!({"toolCall": {"name": "call_mcp_tool", "args": {"ServerName": "agy-memory_engram", "ToolName": "mem_timeline", "Arguments": {"observation_id": 3}}}});
    assert_eq!(env.json(&["hook", "pre-tool-use"], Some(&lazy.to_string())), json!({"decision": "allow"}));
    for name in ["mem_save", "mem_delete", "run_command", "mcp_engram_mem_update"] {
        let v = env.json(&["hook", "pre-tool-use"], Some(&json!({"toolCall": {"name": name}}).to_string()));
        assert_eq!(v, json!({}), "{name}");
    }

    // PostToolUse heat tracking.
    let mem = env.memory_root().join("projects/x__12345678/MEMORY.md");
    for _ in 0..2 {
        let p = json!({"toolCall": {"name": "read_file", "args": {"Path": mem.to_str().unwrap()}}, "cwd": env.repo});
        assert_eq!(env.json(&["hook", "post-tool-use"], Some(&p.to_string())), json!({}));
    }
    assert_eq!(env.json(&["hook", "post-tool-use"], Some(&lazy.to_string())), json!({}));
    let conn = Connection::open(env.memory_root().join("state.db")).unwrap();
    let n: i64 = conn
        .query_row("SELECT usage_count FROM memory_usage WHERE item_key = 'file:projects/x__12345678/MEMORY.md'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 2);
    let e: i64 = conn.query_row("SELECT usage_count FROM memory_usage WHERE item_key = 'engram:3'", [], |r| r.get(0)).unwrap();
    assert_eq!(e, 1);
}

#[test]
fn post_tool_use_is_fast() {
    let env = Env::new();
    let payload = json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "ls -la"}}}).to_string();
    let start = std::time::Instant::now();
    for _ in 0..5 {
        env.json(&["hook", "post-tool-use"], Some(&payload));
    }
    let avg = start.elapsed() / 5;
    assert!(avg < Duration::from_millis(250), "post-tool-use took {avg:?} on average");
}

#[test]
fn session_start_auto_consolidate_triggers_and_guards() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap();
    let repo_id = env.repo_id();

    // 1) backlog == 0 never triggers, even with empty summaries & never consolidated.
    let v0 = env.json(&["hook", "session-start"], Some(&json!({"cwd": repo, "conversationId": "s0"}).to_string()));
    assert_eq!(v0, json!({}));
    let st0 = env.json(&["status", "--cwd", repo, "--json"], None);
    assert_eq!(st0["auto_consolidate_due"], json!(false));
    assert!(st0["auto_consolidate_reason"].is_null());
    assert!(st0["last_auto_trigger_at"].is_null());

    // 1b) Single unconsolidated session with never-consolidated repo is due via >24h rule (check via read-only status).
    env.transcript("s0", &[user("current")], Duration::from_secs(3600));
    env.transcript("s1", &[user("one")], Duration::from_secs(3600));
    env.index(&[("s0", repo, ""), ("s1", repo, "")]);
    let st1 = env.json(&["status", "--cwd", repo, "--json"], None);
    assert_eq!(st1["auto_consolidate_due"], json!(true));
    assert!(st1["auto_consolidate_reason"].as_str().unwrap().contains(">24h since last run"), "{st1}");

    // Seed remaining idle sessions up to 6 total (s0 is current -> 5 unconsolidated).
    let mut rows = vec!["s0".to_string(), "s1".to_string()];
    for i in 2..6 {
        env.transcript(&format!("s{i}"), &[user("hello")], Duration::from_secs(3600));
        rows.push(format!("s{i}"));
    }
    let row_refs: Vec<(&str, &str, &str)> = rows.iter().map(|r| (r.as_str(), repo, "")).collect();
    env.index(&row_refs);

    // 2) Subagent session (rootConversationId != conversationId) never triggers & never writes cooldown.
    let sub = env.json(
        &["hook", "session-start"],
        Some(&json!({"cwd": repo, "conversationId": "sub-1", "rootConversationId": "s0"}).to_string()),
    );
    assert_eq!(sub, json!({}));
    assert!(!env.memory_root().join("state.db").exists());

    // 3) AGY_MEMORY_AUTO_CONSOLIDATE=0 disables trigger & never writes cooldown.
    let dis = env.json_with_env(
        &["hook", "session-start"],
        Some(&json!({"cwd": repo, "conversationId": "s0"}).to_string()),
        &[("AGY_MEMORY_AUTO_CONSOLIDATE", "0")],
    );
    assert_eq!(dis, json!({}));
    assert!(!env.memory_root().join("state.db").exists());

    // 4) status reports due (backlog >= 5) without mutating cooldown.
    let st_due = env.json(&["status", "--cwd", repo, "--json"], None);
    assert_eq!(st_due["auto_consolidate_due"], json!(true));
    assert_eq!(st_due["auto_consolidate_reason"], json!("backlog >= 5"));
    assert!(st_due["last_auto_trigger_at"].is_null());
    assert!(!env.memory_root().join("state.db").exists());

    // 5) Main SessionStart with empty summaries + 5 unconsolidated emits <auto-consolidate-due> & records cooldown.
    let v1 = env.json(
        &["hook", "session-start"],
        Some(&json!({"cwd": repo, "conversationId": "s0", "rootConversationId": "s0"}).to_string()),
    );
    let msg = v1["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
    assert!(msg.contains("<auto-consolidate-due>"), "{msg}");
    assert!(msg.contains("backlog >= 5"), "{msg}");
    assert!(msg.contains("5 unconsolidated"), "{msg}");
    assert!(msg.contains("demo-repo"), "{msg}");
    assert!(msg.contains("s0"), "{msg}");

    let conn = Connection::open(env.memory_root().join("state.db")).unwrap();
    let meta_val: String = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [format!("auto_trigger:{repo_id}")], |r| r.get(0))
        .unwrap();
    assert!(!meta_val.is_empty());

    // 6) Immediate second SessionStart on same repo is suppressed by cooldown.
    let v2 = env.json(&["hook", "session-start"], Some(&json!({"cwd": repo, "conversationId": "s0"}).to_string()));
    assert_eq!(v2, json!({}));
    let st_cd = env.json(&["status", "--cwd", repo, "--json"], None);
    assert_eq!(st_cd["auto_consolidate_due"], json!(false));
    assert_eq!(st_cd["last_auto_trigger_at"], json!(meta_val));

    // 7) With cooldown=0, an in-flight consolidation_runs row (< 30 min) still suppresses trigger.
    conn.execute(
        "INSERT INTO consolidation_runs (run_id, started_at, finished_at, repo_id) VALUES ('run-inflight', strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-5 minutes'), NULL, ?1)",
        [&repo_id],
    )
    .unwrap();
    let v_inf = env.json_with_env(
        &["hook", "session-start"],
        Some(&json!({"cwd": repo, "conversationId": "s0"}).to_string()),
        &[("AGY_MEMORY_AUTO_CONSOLIDATE_COOLDOWN_MINUTES", "0")],
    );
    assert_eq!(v_inf, json!({}));

    // 8) Finish the run recently (< 24h) and reduce backlog to 1 (via AGY_MEMORY_AUTO_CONSOLIDATE_MIN_SESSIONS=10):
    //    must NOT trigger when last run < 24h.
    conn.execute(
        "UPDATE consolidation_runs SET finished_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 hours') WHERE run_id = 'run-inflight'",
        [],
    )
    .unwrap();
    let v_recent = env.json_with_env(
        &["hook", "session-start"],
        Some(&json!({"cwd": repo, "conversationId": "s0"}).to_string()),
        &[
            ("AGY_MEMORY_AUTO_CONSOLIDATE_MIN_SESSIONS", "10"),
            ("AGY_MEMORY_AUTO_CONSOLIDATE_COOLDOWN_MINUTES", "0"),
        ],
    );
    assert_eq!(v_recent, json!({}));

    // 9) Backdate finished_at > 24h ago -> triggers with >24h reason even when backlog < min_sessions!
    conn.execute(
        "UPDATE consolidation_runs SET finished_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-26 hours') WHERE run_id = 'run-inflight'",
        [],
    )
    .unwrap();
    let v_old = env.json_with_env(
        &["hook", "session-start"],
        Some(&json!({"cwd": repo, "conversationId": "s0"}).to_string()),
        &[
            ("AGY_MEMORY_AUTO_CONSOLIDATE_MIN_SESSIONS", "10"),
            ("AGY_MEMORY_AUTO_CONSOLIDATE_COOLDOWN_MINUTES", "0"),
        ],
    );
    let msg_old = v_old["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
    assert!(msg_old.contains("<auto-consolidate-due>"), "{msg_old}");
    assert!(msg_old.contains(">24h since last run"), "{msg_old}");
}

#[test]
fn full_consolidation_pipeline() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap().to_string();
    let repo_id = env.repo_id();
    assert!(repo_id.starts_with("demo-repo__"), "{repo_id}");

    let old = Duration::from_secs(3 * 3600);
    env.transcript("rich", &rich_session(), old);
    env.transcript("trivial", &[user("thanks"), planner("You're welcome.")], old);
    env.transcript("nouser", &[planner("system only")], old);
    env.transcript("current", &[user("consolidate please")], old);
    env.transcript("fresh", &[user("still typing")], Duration::from_secs(5));
    env.transcript("ancient", &[user("old")], Duration::from_secs(30 * 86_400));
    env.transcript("child", &[user("subagent work")], old);
    env.transcript("elsewhere", &[user("other repo")], old);
    let other = env.home.join("other-repo");
    fs::create_dir_all(other.join(".git")).unwrap();
    fs::write(other.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    env.index(&[
        ("rich", &repo, ""),
        ("trivial", &repo, ""),
        ("nouser", "", ""),
        ("current", &repo, ""),
        ("child", "", "rich"),
        ("elsewhere", other.to_str().unwrap(), ""),
    ]);

    // Real-time Engram observation saved from the repo cwd (native project).
    if let Some(bin) = &env.engram_bin {
        let out = Command::new(bin)
            .args(["save", "Linker fix", "Install build-essential when cc is missing (中文检索测试)", "--type", "bugfix"])
            .env("ENGRAM_DATA_DIR", &env.engram_dir)
            .env("ENGRAM_NO_UPDATE_CHECK", "1")
            .env("HOME", &env.home)
            .current_dir(&env.repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    // Empty memory + 3 unconsolidated sessions + never consolidated:
    // SessionStart emits <auto-consolidate-due> on first call, then cooldown suppresses the second.
    let v = env.json(&["hook", "session-start"], Some(&json!({"cwd": repo, "conversationId": "current"}).to_string()));
    let first_msg = v["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
    assert!(first_msg.contains("<auto-consolidate-due>"), "{first_msg}");
    assert!(first_msg.contains(">24h since last run"), "{first_msg}");
    let v_cd = env.json(&["hook", "session-start"], Some(&json!({"cwd": repo, "conversationId": "current"}).to_string()));
    assert_eq!(v_cd, json!({}));

    // ---- prepare
    let prep = env.json(
        &["consolidate", "prepare", "--cwd", &repo, "--days", "7", "--limit", "20", "--current-conversation", "current"],
        None,
    );
    assert_eq!(prep["repo_id"], json!(repo_id));
    let run_id = prep["run_id"].as_str().unwrap().to_string();
    let mut ids: Vec<String> = prep["sessions"].as_array().unwrap().iter().map(|s| s["conversation_id"].as_str().unwrap().to_string()).collect();
    ids.sort();
    assert_eq!(ids, vec!["nouser", "rich", "trivial"], "{prep}");
    let expected_obs = if env.engram_bin.is_some() { 1 } else { 0 };
    assert_eq!(prep["engram_observations_count"], json!(expected_obs), "{prep}");
    assert_eq!(prep["units_count"], json!(2 + expected_obs));
    assert_eq!(prep["nothing_to_do"], json!(false));
    let staging = PathBuf::from(prep["staging_dir"].as_str().unwrap());
    assert!(Path::new(prep["phase1_prompt_path"].as_str().unwrap()).is_file());
    assert!(Path::new(prep["phase1_system_path"].as_str().unwrap()).is_file());
    let staged = read_tree(&staging);
    assert_no_secrets(&staged, "staging");
    assert!(staged.contains("[REDACTED_SECRET]"));
    assert!(staged.contains("[REDACTED_PRIVATE]"));
    assert!(staged.contains("以后所有回复用中文"));
    assert!(staged.contains("linker `cc` not found"));
    assert!(staged.contains("OK_TOOL_EVIDENCE_MARKER"), "successful tool outputs must be preserved in tiered transcript");
    let rich_staged = fs::read_to_string(staging.join("sessions/rich.md")).unwrap();
    assert!(rich_staged.contains("rollout_primary_git_branch_hint: main"), "git branch must be captured on session unit: {rich_staged}");
    assert!(env.memory_root().join(".git").is_dir());

    // ---- apply-phase1
    let mut results = vec![
        json!({"conversation_id": "rich", "status": "ok",
               "rollout_slug": "bundled-sqlite-decision",
               "rollout_summary": "# Bundled SQLite\nDecided to use rusqlite bundled. Linker error fixed via build-essential.",
               "raw_memory": "- Use rusqlite `bundled` feature [1]\n- `cc` missing => install build-essential",
               "global_raw_memory": "- User prefers replies in Chinese"}),
        json!({"conversation_id": "trivial", "status": "noop"}),
        json!({"conversation_id": "not-in-run", "status": "noop"}),
    ];
    if env.engram_bin.is_some() {
        results.push(json!({"conversation_id": format!("engram-{run_id}"), "status": "ok", "rollout_slug": "engram-linker",
            "rollout_summary": "Engram: linker fix", "raw_memory": "- build-essential fixes missing cc"}));
    }
    let input = staging.join("phase1_results.json");
    fs::write(&input, serde_json::to_string(&results).unwrap()).unwrap();
    let applied = env.json(&["consolidate", "apply-phase1", "--run-id", &run_id, "--input", input.to_str().unwrap()], None);
    assert_eq!(applied["has_changes"], json!(true), "{applied}");
    assert_eq!(applied["unknown"], json!(["not-in-run"]));
    assert_eq!(applied["noop"], json!(2), "trivial + auto-noop nouser");
    let diff_path = PathBuf::from(applied["diff_path"].as_str().unwrap());
    assert_eq!(diff_path, env.memory_root().join("phase2_workspace_diff.md"));
    let diff = fs::read_to_string(&diff_path).unwrap();
    assert!(diff.contains("rollout_summaries/"), "{diff}");
    assert!(Path::new(applied["phase2_prompt_path"].as_str().unwrap()).is_file());
    let project_dir = env.memory_root().join("projects").join(&repo_id);
    let rollouts: Vec<_> = fs::read_dir(project_dir.join("rollout_summaries")).unwrap().flatten().collect();
    assert_eq!(rollouts.len(), 1 + expected_obs);
    // Slim dual-layer: no raw_memories.md, compact <= 2 KB global signal, ad_hoc extension seeded.
    assert!(!project_dir.join("raw_memories.md").exists(), "raw_memories.md must be removed");
    assert!(!env.memory_root().join("global/raw_memories.md").exists(), "global raw_memories.md must be removed");
    assert!(env.memory_root().join("extensions/ad_hoc/instructions.md").is_file(), "ad_hoc instructions must be seeded");
    let global_rollouts: Vec<_> = fs::read_dir(env.memory_root().join("global/rollout_summaries")).unwrap().flatten().collect();
    assert_eq!(global_rollouts.len(), 1);
    let global_sig = fs::read_to_string(global_rollouts[0].path()).unwrap();
    assert!(global_sig.len() <= 2_048, "global signal too large: {}", global_sig.len());
    assert!(global_sig.contains("prefers replies in Chinese"));
    assert!(!global_sig.contains("Decided to use rusqlite bundled"), "global signal must not duplicate project rollout_summary");

    // ---- simulated Phase 2 edits (first test strict validation rejection + baseline preservation)
    let valid_global_summary = format!(
        "v1\n\n## User Profile\nDev.\n\n## User preferences\n- Reply in Chinese.\n- leaked {SECRET_GITHUB}\n\n## General Tips\n- Check logs.\n\n## What's in Memory\n- Global prefs\n"
    );
    let valid_project_summary = "v1\n\n## User Profile\nDemo repo.\n\n## User preferences\n- Bundled sqlite.\n\n## General Tips\n- Install build-essential.\n\n## What's in Memory\n- build\n";

    // Write invalid over-budget summary with broken citation -> validate reports invalid.
    fs::write(env.memory_root().join("global/memory_summary.md"), &valid_global_summary).unwrap();
    let long = format!("v1\n\n## User Profile\nX\n\n## User preferences\n- Y\n\n## General Tips\n- Z\n\n## What's in Memory\n- rollout_summaries/nonexistent.md — missing\n{}", "- bundled sqlite decision and linker fix details\n".repeat(300));
    fs::write(project_dir.join("memory_summary.md"), &long).unwrap();

    let invalid_val = env.json(&["consolidate", "validate", "--run-id", run_id.as_str()], None);
    assert_eq!(invalid_val["valid"], json!(false), "{invalid_val}");
    let err_str = invalid_val["errors"][0].as_str().unwrap();
    assert!(err_str.contains("exceeds budget") || err_str.contains("Codex V2 byte cap"), "{invalid_val}");
    assert!(err_str.contains("nonexistent.md"), "strict citation check must reject missing rollout: {invalid_val}");

    // Fix summary to strictly valid V2 version -> validate passes (no MEMORY.md needed).
    fs::write(project_dir.join("memory_summary.md"), valid_project_summary).unwrap();
    let ok_val = env.json(&["consolidate", "validate", "--run-id", run_id.as_str()], None);
    assert_eq!(ok_val["valid"], json!(true), "{ok_val}");

    // ---- finalize (resets git repo to single commit!)
    let mut args = vec!["consolidate", "finalize", "--run-id", run_id.as_str()];
    if env.engram_bin.is_none() {
        args.push("--no-engram-sync");
    }
    let fin = env.json(&args, None);
    let sha = fin["commit_sha"].as_str().unwrap().to_string();
    assert_eq!(sha.len(), 40, "{fin}");
    assert_eq!(fin["baseline_reset"], json!(true));
    assert_eq!(fin["sessions_consolidated"], json!(3));
    assert!(!diff_path.exists());
    assert!(!staging.exists());
    let mem_text = read_tree(&env.memory_root());
    assert_no_secrets(&mem_text, "memory root");
    assert!(!mem_text.contains("hunter2hunter2"));
    let global_summary = fs::read_to_string(env.memory_root().join("global/memory_summary.md")).unwrap();
    assert!(global_summary.starts_with("v1\n"));
    assert!(global_summary.contains("[REDACTED_SECRET]"));
    let project_summary = fs::read_to_string(project_dir.join("memory_summary.md")).unwrap();
    assert!(project_summary.starts_with("v1\n"));
    assert!(project_summary.chars().count() <= 5200, "{}", project_summary.chars().count());

    let git = |args: &[&str]| {
        let o = Command::new("git").arg("-C").arg(env.memory_root()).args(args).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    assert_eq!(git(&["rev-parse", "HEAD"]), sha);
    assert_eq!(git(&["rev-list", "--count", "HEAD"]), "1", "finalize must reset git repository to single commit");
    assert_eq!(git(&["status", "--porcelain"]), "", "memory root must be clean after finalize");
    let tracked = git(&["ls-files"]);
    assert!(!tracked.contains("state.db") && !tracked.contains(".staging") && !tracked.contains("phase2_workspace_diff"));

    let conn = Connection::open(env.memory_root().join("state.db")).unwrap();
    let statuses: Vec<(String, String)> = conn
        .prepare("SELECT conversation_id, status FROM sessions WHERE consolidated_at IS NOT NULL ORDER BY conversation_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        statuses,
        vec![("nouser".into(), "noop".into()), ("rich".into(), "consolidated".into()), ("trivial".into(), "noop".into())]
    );
    let (run_commit, finished): (String, Option<String>) = conn
        .query_row("SELECT commit_sha, finished_at FROM consolidation_runs WHERE run_id = ?1", [&run_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!(run_commit, sha);
    assert!(finished.is_some());

    if env.engram_bin.is_some() {
        assert!(fin["engram_synced"].as_i64().unwrap() >= 3, "{fin}");
        let edb = Connection::open(env.engram_dir.join("engram.db")).unwrap();
        let topic = format!("consolidated/{repo_id}/memory-summary");
        let (n, project): (i64, String) = edb
            .query_row(
                "SELECT COUNT(*), MAX(project) FROM observations WHERE LOWER(topic_key) = LOWER(?1) AND deleted_at IS NULL",
                [&topic],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(project, "demo-repo", "upserts must use Engram's native project name");
        let leaked: i64 = edb
            .query_row("SELECT COUNT(*) FROM observations WHERE content LIKE '%ghp_%' OR content LIKE '%sk-proj-%'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(leaked, 0);
    }

    // SessionStart now injects both layers (no auto-consolidate trigger since backlog == 0).
    let v = env.json(&["hook", "session-start"], Some(&json!({"cwd": repo, "conversationId": "x"}).to_string()));
    let msg = v["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
    assert!(msg.contains("## Global memory summary") && msg.contains("## Project memory summary"));
    assert!(msg.contains("Engram project: demo-repo"));
    assert!(!msg.contains("<auto-consolidate-due>"), "{msg}");

    // ---- second run: nothing new -> no lease acquired, no staging dir created.
    let prep2 = env.json(&["consolidate", "prepare", "--cwd", &repo, "--current-conversation", "current"], None);
    assert_eq!(prep2["sessions"], json!([]), "{prep2}");
    assert_eq!(prep2["engram_observations_count"], json!(0), "own consolidated/ upserts must not loop back: {prep2}");
    assert_eq!(prep2["nothing_to_do"], json!(true));
    assert_eq!(prep2["lease_acquired"], json!(false));
    assert!(prep2["staging_dir"].is_null());
    let run2 = prep2["run_id"].as_str().unwrap().to_string();
    let lease_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM consolidation_runs WHERE run_id = ?1", [&run2], |r| r.get(0))
        .unwrap();
    assert_eq!(lease_count, 0, "nothing_to_do must not create a consolidation_runs lease");
    assert!(!env.memory_root().join("phase2_workspace_diff.md").exists());
    assert_eq!(git(&["rev-parse", "HEAD"]), sha, "no new commit without changes");

    // Resumed conversation becomes eligible again; verify strict finalize failure rejects + preserves baseline.
    env.transcript("rich", &[rich_session(), vec![user("one more thing")]].concat(), Duration::from_secs(600));
    let prep3 = env.json(&["consolidate", "prepare", "--cwd", &repo, "--current-conversation", "current"], None);
    let ids3: Vec<&str> = prep3["sessions"].as_array().unwrap().iter().map(|s| s["conversation_id"].as_str().unwrap()).collect();
    assert_eq!(ids3, vec!["rich"]);
    let run3 = prep3["run_id"].as_str().unwrap().to_string();
    let staging3 = PathBuf::from(prep3["staging_dir"].as_str().unwrap());
    let res3 = staging3.join("phase1_results.json");
    fs::write(
        &res3,
        serde_json::to_string(&vec![json!({"conversation_id": "rich", "status": "ok", "rollout_slug": "rich-v2",
            "rollout_summary": "Updated summary", "raw_memory": "- new fact"})])
        .unwrap(),
    )
    .unwrap();
    let app3 = env.json(&["consolidate", "apply-phase1", "--run-id", &run3, "--input", res3.to_str().unwrap()], None);
    assert_eq!(app3["has_changes"], json!(true));
    // Corrupt project summary (missing required headings) -> finalize MUST fail and restore valid baseline!
    fs::write(project_dir.join("memory_summary.md"), "v1\nbroken summary\n").unwrap();
    let bad_fin = env.run(&["consolidate", "finalize", "--run-id", &run3, "--no-engram-sync"], None);
    assert!(!bad_fin.status.success(), "invalid summary must make finalize fail");
    let bad_json: Value = serde_json::from_slice(&bad_fin.stdout).unwrap();
    assert!(bad_json["error"].as_str().unwrap().contains("baseline preserved"));
    assert_eq!(
        fs::read_to_string(project_dir.join("memory_summary.md")).unwrap(),
        valid_project_summary,
        "previous valid baseline must be restored on validation failure"
    );
    let (r3_status, r3_err): (String, Option<String>) = conn
        .query_row("SELECT status, error_message FROM consolidation_runs WHERE run_id = ?1", [&run3], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!(r3_status, "failed");
    assert!(r3_err.unwrap().contains("missing required heading"));

    // ---- status (last finished run remains run_id, not failed run3)
    let st = env.json(&["status", "--cwd", &repo, "--json"], None);
    assert_eq!(st["repo"]["repo_id"], json!(repo_id));
    assert_eq!(st["global"]["memory_summary"]["exists"], json!(true));
    assert_eq!(st["project"]["memory_summary"]["over_budget"], json!(false));
    assert_eq!(st["last_consolidation"]["repo"]["run_id"], json!(run_id));
    assert!(st["active_lease"].is_null());
    assert!(st["phase2"]["reasoning_effort"].is_string());
    assert_eq!(st["auto_consolidate_due"], json!(false));
    assert!(st["auto_consolidate_reason"].is_null());
    assert!(st["last_auto_trigger_at"].is_string());
    let human = env.run(&["status", "--cwd", &repo], None);
    assert!(human.status.success());
    let human_out = String::from_utf8_lossy(&human.stdout);
    assert!(human_out.contains(&repo_id));
    assert!(human_out.contains("Auto-consolidate:"));
}

#[test]
fn consolidate_errors_are_json() {
    let env = Env::new();
    let out = env.run(&["consolidate", "apply-phase1", "--run-id", "../../etc", "--input", "/nonexistent"], None);
    assert!(!out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["error"].as_str().unwrap().contains("invalid run id"));
    let out = env.run(&["consolidate", "finalize", "--run-id", "unknown-run"], None);
    assert!(!out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["error"].is_string());
}

#[test]
fn config_persistence_dynamic_models_and_session_summary_counting_e2e() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap();
    let repo_id = env.repo_id();

    fs::create_dir_all(env.memory_root().join("global")).unwrap();
    fs::create_dir_all(env.memory_root().join("projects").join(&repo_id)).unwrap();
    fs::write(
        env.memory_root().join("global/memory_summary.md"),
        "v1\n\n## User Profile\nDev\n\n## User preferences\n- Global rule\n\n## General Tips\n- Tip\n\n## What's in Memory\n- global\n",
    )
    .unwrap();
    fs::write(
        env.memory_root().join("projects").join(&repo_id).join("memory_summary.md"),
        "v1\n\n## User Profile\nRepo\n\n## User preferences\n- Project rule\n\n## General Tips\n- Tip\n\n## What's in Memory\n- project\n",
    )
    .unwrap();
    fs::write(
        env.memory_root().join("config.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "auto_consolidate": {
                "enabled": true,
                "model": "Gemini Hydrogen (Low)",
                "min_sessions": 2,
                "max_hours": 12
            },
            "manual_consolidate": {
                "model": "Gemini Neon (Medium)"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    env.transcript("c0", &[user("cur")], Duration::from_secs(3600));
    env.transcript("c1", &[user("one")], Duration::from_secs(3600));
    env.transcript("c2", &[user("two")], Duration::from_secs(3600));
    env.index(&[("c0", repo, ""), ("c1", repo, ""), ("c2", repo, "")]);

    // SessionStart emits custom auto_model from config.json and increments both summary usage counters.
    let ss = env.json(&["hook", "session-start"], Some(&json!({"cwd": repo, "conversationId": "c0"}).to_string()));
    let msg = ss["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
    assert!(msg.contains("Model: Gemini Hydrogen (Low)"), "{msg}");
    assert!(msg.contains("backlog >= 2"), "{msg}");

    let conn = Connection::open(env.memory_root().join("state.db")).unwrap();
    let g_count: i64 = conn
        .query_row("SELECT usage_count FROM memory_usage WHERE item_key = 'file:global/memory_summary.md'", [], |r| r.get(0))
        .unwrap();
    let p_count: i64 = conn
        .query_row(
            "SELECT usage_count FROM memory_usage WHERE item_key = ?1",
            [format!("file:projects/{repo_id}/memory_summary.md")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(g_count, 1);
    assert_eq!(p_count, 1);

    // consolidate prepare emits models from config.json.
    let prep = env.json(&["consolidate", "prepare", "--cwd", repo, "--current-conversation", "c0"], None);
    assert_eq!(prep["models"]["manual"], json!("Gemini Neon (Medium)"));
    assert_eq!(prep["models"]["auto"], json!("Gemini Hydrogen (Low)"));

    // Env overrides beat config.json in status and prepare.
    let st = env.json_with_env(
        &["status", "--cwd", repo, "--json"],
        None,
        &[
            ("AGY_MEMORY_AUTO_MODEL", "flash_lite"),
            ("AGY_MEMORY_MANUAL_MODEL", "pro"),
        ],
    );
    assert_eq!(st["models"]["auto"], json!("flash_lite"));
    assert_eq!(st["models"]["manual"], json!("pro"));
}

#[cfg(unix)]
fn write_mock_engram_bin(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("mock-engram");
    let script = r#"#!/usr/bin/env python3
import os, sqlite3, sys
from datetime import datetime, timezone

db = os.path.join(os.environ["ENGRAM_DATA_DIR"], "engram.db")
os.makedirs(os.path.dirname(db), exist_ok=True)
conn = sqlite3.connect(db)
conn.execute(
    """CREATE TABLE IF NOT EXISTS observations (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        type TEXT,
        title TEXT,
        content TEXT,
        project TEXT,
        scope TEXT DEFAULT 'project',
        topic_key TEXT,
        pinned INTEGER DEFAULT 0,
        revision_count INTEGER DEFAULT 1,
        duplicate_count INTEGER DEFAULT 1,
        created_at TEXT DEFAULT (datetime('now')),
        updated_at TEXT DEFAULT (datetime('now')),
        deleted_at TEXT
    )"""
)
args = sys.argv[1:]
now = datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S")
cmd = args[0] if args else ""

if cmd == "delete":
    obs_id = int(args[1])
    if "--hard" in args[2:]:
        conn.execute("DELETE FROM observations WHERE id = ?", (obs_id,))
    else:
        conn.execute("UPDATE observations SET deleted_at = ?, updated_at = ? WHERE id = ?", (now, now, obs_id))
    conn.commit()
elif cmd == "save":
    obs_type, project, scope, topic = "manual", "global", "project", None
    pos = []
    i = 1
    while i < len(args):
        if args[i] == "--":
            pos.extend(args[i + 1:])
            break
        elif args[i] == "--type": obs_type = args[i + 1]; i += 2
        elif args[i] == "--project": project = args[i + 1]; i += 2
        elif args[i] == "--scope": scope = args[i + 1]; i += 2
        elif args[i] == "--topic": topic = args[i + 1]; i += 2
        else:
            pos.append(args[i])
            i += 1
    title, content = pos[0], pos[1]
    if topic:
        # Match real engram 3.9.0 which unconditionally lowercases topic_key on save.
        topic = topic.lower()
        row = conn.execute("SELECT id FROM observations WHERE LOWER(topic_key) = LOWER(?) AND deleted_at IS NULL", (topic,)).fetchone()
        if row:
            conn.execute(
                "UPDATE observations SET title=?, content=?, type=?, project=?, scope=?, revision_count=revision_count+1, updated_at=? WHERE id=?",
                (title, content, obs_type, project, scope, now, row[0]),
            )
            conn.commit()
            sys.exit(0)
    conn.execute(
        "INSERT INTO observations (type, title, content, project, scope, topic_key, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?)",
        (obs_type, title, content, project, scope, topic, now, now),
    )
    conn.commit()
else:
    sys.stderr.write(f"unknown cmd: {cmd}\n")
    sys.exit(2)
"#;
    fs::write(&path, script).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn mcp_ui_stdio_jsonrpc_full_e2e() {
    let env = Env::new();
    let repo_id = env.repo_id();

    let mock_engram_bin = env.engram_bin.is_none().then(|| write_mock_engram_bin(&env.home));

    // Seed Engram DB (using real `engram` CLI if present so real triggers & `engram search` are exercised).
    if let Some(bin) = &env.engram_bin {
        for (title, content, mem_type, project, topic) in [
            ("ADR UniqueAlpha", "RingBuffer architectural decision details", "decision", "demo-repo", "adr/ring"),
            ("Bugfix Beta", "Fixed CUDA stream stall", "bugfix", "demo-repo", "fix/cuda"),
            ("Consolidated Rollout", "Rolled up session content", "summary", "global", "consolidated/global/2026-12-23_ui_test_rollout-abcd"),
        ] {
            let out = Command::new(bin)
                .args(["save", title, content, "--type", mem_type, "--project", project, "--topic", topic])
                .env("ENGRAM_DATA_DIR", &env.engram_dir)
                .env("ENGRAM_NO_UPDATE_CHECK", "1")
                .env("HOME", &env.home)
                .current_dir(&env.repo)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }
    } else {
        let conn = Connection::open(env.engram_dir.join("engram.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE observations (id INTEGER PRIMARY KEY AUTOINCREMENT, type TEXT, title TEXT, content TEXT,
                project TEXT, scope TEXT DEFAULT 'project', topic_key TEXT, pinned INTEGER DEFAULT 0,
                revision_count INTEGER DEFAULT 1, duplicate_count INTEGER DEFAULT 1,
                created_at TEXT DEFAULT (datetime('now')), updated_at TEXT DEFAULT (datetime('now')), deleted_at TEXT);
             INSERT INTO observations (type, title, content, project, scope, topic_key) VALUES
              ('decision', 'ADR UniqueAlpha', 'RingBuffer architectural decision details', 'demo-repo', 'project', 'adr/ring'),
              ('bugfix', 'Bugfix Beta', 'Fixed CUDA stream stall', 'demo-repo', 'project', 'fix/cuda'),
              ('summary', 'Consolidated Rollout', 'Rolled up session content', 'global', 'personal', 'consolidated/global/2026-12-23_ui_test_rollout-abcd');",
        )
        .unwrap();
    }

    // Seed handbook git repo.
    let global_dir = env.memory_root().join("global");
    fs::create_dir_all(global_dir.join("rollout_summaries")).unwrap();
    fs::create_dir_all(env.memory_root().join("projects").join(&repo_id).join("rollout_summaries")).unwrap();
    fs::write(global_dir.join("memory_summary.md"), "v1\n- Always reply in Chinese\n").unwrap();
    fs::write(global_dir.join("MEMORY.md"), "# Global Handbook\n- Pref 1\n").unwrap();
    let rollout_rel = "global/rollout_summaries/2026-12-23_ui_test_rollout-abcd.md";
    fs::write(env.memory_root().join(rollout_rel), "thread_id: t1\nupdated_at: 2026-12-23T09:00:00Z\n\nRollout details\n").unwrap();
    fs::write(env.memory_root().join(".gitignore"), "state.db*\n.staging/\nphase2_workspace_diff.md\nconfig.json\nconfig.json.tmp\n").unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "agy-memory"][..],
        &["config", "user.email", "agy-memory@local"][..],
        &["add", "-A"][..],
        &["commit", "-q", "-m", "seed initial handbooks"][..],
    ] {
        assert!(Command::new("git").arg("-C").arg(env.memory_root()).args(args).status().unwrap().success());
    }
    let initial_sha = String::from_utf8_lossy(
        &Command::new("git").arg("-C").arg(env.memory_root()).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    )
    .trim()
    .to_string();

    // Helper to send a batch of JSON-RPC requests to `agy-memory mcp-ui`.
    let rpc_batch = |requests: &[Value], extra_env: &[(&str, &str)]| -> Vec<Value> {
        let mut stdin_buf = String::new();
        for req in requests {
            stdin_buf.push_str(&serde_json::to_string(req).unwrap());
            stdin_buf.push('\n');
        }
        let mut merged_env: Vec<(&str, &str)> = Vec::with_capacity(extra_env.len() + 1);
        if let Some(mock_bin) = &mock_engram_bin {
            merged_env.push(("AGY_MEMORY_ENGRAM_BIN", mock_bin.to_str().unwrap()));
        }
        merged_env.extend_from_slice(extra_env);
        let out = env.run_with_env(&["mcp-ui"], Some(&stdin_buf), &merged_env);
        assert!(out.status.success(), "mcp-ui stderr={}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad jsonrpc line {l:?}: {e}")))
            .collect()
    };

    // 1. Handshake, resource, tools/list, and read-only calls.
    let resps = rpc_batch(
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"resources/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"ui://agy-memory/app.html"}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"open_memory_dashboard","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"ui_list_memories","arguments":{"query":"UniqueAlpha","important_only":true}}}),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"ui_get_handbooks","arguments":{"scope":"global"}}}),
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"ui_get_rollout_detail","arguments":{"rel_path":"../etc/passwd"}}}),
        ],
        &[],
    );
    assert_eq!(resps.len(), 8, "notification must produce no reply");
    assert!(resps[0]["result"]["capabilities"]["tools"].is_object());
    assert!(resps[0]["result"]["capabilities"]["resources"].is_object());
    assert_eq!(resps[1]["result"]["resources"][0]["mimeType"], "text/html;profile=mcp-app");
    assert_eq!(resps[2]["result"]["contents"][0]["mimeType"], "text/html;profile=mcp-app");
    assert!(!resps[2]["result"]["contents"][0]["text"].as_str().unwrap().is_empty());

    let tools = resps[3]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 24);
    for mem_tool in ["memory_list", "memory_read", "memory_search", "memory_add_note"] {
        let t = tools
            .iter()
            .find(|t| t["name"] == mem_tool)
            .unwrap_or_else(|| panic!("missing {mem_tool}"));
        assert!(t.get("_meta").is_none(), "{mem_tool} must be model-visible");
    }
    assert!(tools.iter().any(|t| t["name"] == "ui_fetch_gateway_models"));
    assert!(tools.iter().any(|t| t["name"] == "ui_get_ops_status"));
    assert!(tools.iter().any(|t| t["name"] == "ui_trigger_consolidate"));
    assert!(tools.iter().any(|t| t["name"] == "ui_release_lease"));
    assert!(tools.iter().any(|t| t["name"] == "ui_scan_external_sessions"));
    assert!(tools.iter().any(|t| t["name"] == "ui_preview_external_session"));
    assert!(tools.iter().any(|t| t["name"] == "ui_trigger_external_import"));
    let open_tool = tools.iter().find(|t| t["name"] == "open_memory_dashboard").unwrap();
    assert_eq!(open_tool["_meta"]["com.google.antigravity/ui"]["entrypoints"], json!([{"type":"global","title":"记忆"}]));

    let ov = &resps[4]["result"]["structuredContent"]["overview"];
    assert_eq!(ov["active_memories"], 3);
    assert!(
        ov["project_scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["repo_id"] == repo_id && m["engram_project"] == "demo-repo"),
        "overview must expose project_scopes: {ov}"
    );
    assert!(
        ov["summaries"][0]["bytes"].as_u64().is_some(),
        "overview summaries must expose UTF-8 byte length: {ov}"
    );
    let init_list = &resps[4]["result"]["structuredContent"]["initial_memories"];
    assert_eq!(init_list["total"], 3);
    assert_eq!(init_list["items"].as_array().unwrap().len(), 3);
    let init_ops = &resps[4]["result"]["structuredContent"]["ops"];
    assert_eq!(init_ops["backlog_global"], ov["backlog_sessions"], "dashboard init must include ops: {}", resps[4]);
    assert!(serde_json::to_string(&resps[4]).unwrap().len() < 50_000);

    let list_sc = &resps[5]["result"]["structuredContent"];
    assert_eq!(list_sc["total"], 1);
    let adr_id = list_sc["items"][0]["id"].as_i64().unwrap();
    assert_eq!(list_sc["items"][0]["is_important"], true);

    assert_eq!(resps[6]["result"]["structuredContent"]["rollouts"].as_array().unwrap().len(), 1);
    assert_eq!(resps[7]["result"]["isError"], true, "path traversal must be rejected");

    // 2. Mutation lifecycle: detail -> pin -> unforced soft_delete blocked -> force soft_delete -> recycle bin -> restore -> hard_delete.
    let mut_resps = rpc_batch(
        &[
            json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"ui_get_memory_detail","arguments":{"id":adr_id}}}),
            json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"ui_mutate_memory","arguments":{"action":"pin","ids":[adr_id]}}}),
            json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"ui_mutate_memory","arguments":{"action":"soft_delete","ids":[adr_id]}}}),
            json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"ui_mutate_memory","arguments":{"action":"soft_delete","ids":[adr_id],"force_pinned":true}}}),
            json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"ui_list_memories","arguments":{"deleted_only":true}}}),
        ],
        &[],
    );
    assert!(mut_resps[0]["result"]["structuredContent"]["content"].as_str().unwrap().contains("RingBuffer"));
    assert_eq!(mut_resps[1]["result"]["structuredContent"]["ok"], true);
    assert_eq!(mut_resps[2]["result"]["structuredContent"]["ok"], false);
    assert_eq!(mut_resps[2]["result"]["structuredContent"]["pinned_blocked_ids"], json!([adr_id]));
    assert_eq!(mut_resps[3]["result"]["structuredContent"]["ok"], true);
    assert_eq!(mut_resps[4]["result"]["structuredContent"]["total"], 1);

    if let Some(bin) = &env.engram_bin {
        let search_out = Command::new(bin)
            .args(["search", "UniqueAlpha", "--project", "demo-repo"])
            .env("ENGRAM_DATA_DIR", &env.engram_dir)
            .env("ENGRAM_NO_UPDATE_CHECK", "1")
            .env("HOME", &env.home)
            .current_dir(&env.repo)
            .output()
            .unwrap();
        let search_txt = String::from_utf8_lossy(&search_out.stdout);
        assert!(!search_txt.contains("ADR UniqueAlpha"), "soft-deleted item must disappear from engram search: {search_txt}");
    }

    let mut_resps2 = rpc_batch(
        &[
            json!({"jsonrpc":"2.0","id":15,"method":"tools/call","params":{"name":"ui_mutate_memory","arguments":{"action":"restore","ids":[adr_id]}}}),
            json!({"jsonrpc":"2.0","id":16,"method":"tools/call","params":{"name":"ui_mutate_memory","arguments":{"action":"hard_delete","ids":[adr_id],"force_pinned":true}}}),
        ],
        &[],
    );
    assert_eq!(mut_resps2[0]["result"]["structuredContent"]["ok"], true);
    assert_eq!(mut_resps2[1]["result"]["structuredContent"]["ok"], true);

    if let Some(bin) = &env.engram_bin {
        let search_out = Command::new(bin)
            .args(["search", "Bugfix", "--project", "demo-repo"])
            .env("ENGRAM_DATA_DIR", &env.engram_dir)
            .env("ENGRAM_NO_UPDATE_CHECK", "1")
            .env("HOME", &env.home)
            .current_dir(&env.repo)
            .output()
            .unwrap();
        assert!(search_out.status.success(), "engram search must succeed after hard_delete");
        let txt = String::from_utf8_lossy(&search_out.stdout);
        assert!(txt.contains("Bugfix Beta"), "expected Bugfix Beta in engram search output: {txt}");
        let gone_out = Command::new(bin)
            .args(["search", "UniqueAlpha", "--project", "demo-repo"])
            .env("ENGRAM_DATA_DIR", &env.engram_dir)
            .env("ENGRAM_NO_UPDATE_CHECK", "1")
            .env("HOME", &env.home)
            .current_dir(&env.repo)
            .output()
            .unwrap();
        assert!(gone_out.status.success());
        assert!(!String::from_utf8_lossy(&gone_out.stdout).contains("ADR UniqueAlpha"));
    }

    // 3. Handbook delete_rollout (+ paired Engram soft-delete, leaves dirty diff for next Phase 2) -> removed save_handbook/create/update & revert_to_commit rejected -> config save & env override.
    let _ = initial_sha;
    let hb_resps = rpc_batch(
        &[
            json!({"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"ui_mutate_handbook","arguments":{"action":"delete_rollout","rel_path":"global/memory_summary.md"}}}),
            json!({"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"ui_mutate_handbook","arguments":{"action":"delete_rollout","rel_path":rollout_rel,"also_soft_delete_engram":true}}}),
            json!({"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"ui_get_handbooks","arguments":{"scope":"global"}}}),
            json!({"jsonrpc":"2.0","id":23,"method":"tools/call","params":{"name":"ui_mutate_handbook","arguments":{"action":"revert_to_commit"}}}),
            json!({"jsonrpc":"2.0","id":24,"method":"tools/call","params":{"name":"ui_save_config","arguments":{"config":{"auto_consolidate":{"enabled":false,"model":"Gemini Hydrogen (High)","min_sessions":8,"max_hours":48,"min_idle_minutes":20,"max_fail_count":6},"manual_consolidate":{"model":"Gemini Neon (High)"},"phase2":{"gateway_model":"gpt-5.4-mini","gateway_protocol":"anthropic_messages","disable_thinking":false,"reasoning_effort":"medium"},"update":{"auto_enabled":false,"channel":"beta","check_interval_hours":12}}}}}),
            json!({"jsonrpc":"2.0","id":25,"method":"tools/call","params":{"name":"ui_mutate_handbook","arguments":{"action":"save_handbook","scope":"global","content":"v1\n"}}}),
            json!({"jsonrpc":"2.0","id":26,"method":"tools/call","params":{"name":"ui_mutate_memory","arguments":{"action":"create","ids":[]}}}),
            json!({"jsonrpc":"2.0","id":27,"method":"tools/call","params":{"name":"ui_mutate_memory","arguments":{"action":"update","ids":[1]}}}),
        ],
        &[
            ("AGY_MEMORY_AUTO_MODEL", "pro"),
            ("AGY_MEMORY_MIN_IDLE_MINUTES", "30"),
            ("AGY_MEMORY_MAX_FAIL_COUNT", "9"),
            ("AGY_MEMORY_PHASE2_GATEWAY_PROTOCOL", "openai_chat"),
        ],
    );
    assert_eq!(hb_resps[0]["result"]["isError"], true, "deleting memory_summary.md must fail");
    assert_eq!(hb_resps[1]["result"]["structuredContent"]["ok"], true);
    assert_eq!(hb_resps[1]["result"]["structuredContent"]["engram_soft_deleted"], 1);
    assert!(hb_resps[1]["result"]["structuredContent"]["commit_sha"].is_null(), "delete_rollout must leave deletion in diff");
    assert_eq!(hb_resps[2]["result"]["structuredContent"]["baseline"]["dirty_files_count"], 1);
    assert_eq!(hb_resps[3]["result"]["isError"], true, "revert_to_commit must be rejected");
    assert_eq!(hb_resps[5]["result"]["isError"], true, "save_handbook must be rejected");
    assert_eq!(hb_resps[6]["result"]["isError"], true, "create must be rejected");
    assert_eq!(hb_resps[7]["result"]["isError"], true, "update must be rejected");

    let cfg_sc = &hb_resps[4]["result"]["structuredContent"];
    assert_eq!(cfg_sc["saved"], true);
    assert_eq!(cfg_sc["config"]["auto_consolidate"]["model"], "Gemini Hydrogen (High)");
    assert_eq!(cfg_sc["config"]["auto_consolidate"]["min_idle_minutes"], 20);
    assert_eq!(cfg_sc["config"]["auto_consolidate"]["max_fail_count"], 6);
    assert_eq!(cfg_sc["config"]["phase2"]["gateway_protocol"], "anthropic_messages");
    assert_eq!(cfg_sc["effective"]["auto_consolidate"]["model"], "pro");
    assert_eq!(cfg_sc["effective"]["auto_consolidate"]["min_idle_minutes"], 30);
    assert_eq!(cfg_sc["effective"]["auto_consolidate"]["max_fail_count"], 9);
    assert_eq!(cfg_sc["effective"]["phase2"]["gateway_protocol"], "openai_chat");
    assert_eq!(cfg_sc["config"]["update"]["channel"], "beta");
    assert_eq!(cfg_sc["env_overrides"]["auto_consolidate.model"]["env_var"], "AGY_MEMORY_AUTO_MODEL");
    assert_eq!(cfg_sc["env_overrides"]["auto_consolidate.min_idle_minutes"]["env_var"], "AGY_MEMORY_MIN_IDLE_MINUTES");
    assert_eq!(cfg_sc["env_overrides"]["auto_consolidate.max_fail_count"]["env_var"], "AGY_MEMORY_MAX_FAIL_COUNT");
    assert_eq!(cfg_sc["env_overrides"]["phase2.gateway_protocol"]["env_var"], "AGY_MEMORY_PHASE2_GATEWAY_PROTOCOL");
    assert!(env.memory_root().join("config.json").is_file());
}

// ------------------------------------------------------------ Wave 2 E2E tests

use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

fn read_http_request(stream: &mut std::net::TcpStream) -> (String, String, String) {
    let Ok(cloned) = stream.try_clone() else {
        return (String::new(), String::new(), String::new());
    };
    let mut reader = BufReader::new(cloned);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return (String::new(), String::new(), String::new());
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut content_len = 0usize;
    let mut expect_continue = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("expect") && v.to_ascii_lowercase().contains("100-continue") {
                expect_continue = true;
            }
        }
    }
    if expect_continue {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        let _ = stream.flush();
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        use std::io::Read;
        if reader.read_exact(&mut body).is_err() {
            return (String::new(), String::new(), String::new());
        }
    }
    (method, path, String::from_utf8_lossy(&body).into_owned())
}

fn send_http_json(stream: &mut std::net::TcpStream, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        429 => "Too Many Requests",
        _ => "Error",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

fn start_mock_gateway<F>(handler: F) -> (String, std::thread::JoinHandle<()>)
where
    F: Fn(&str, &str, &str) -> (u16, String) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://127.0.0.1:{}", addr.port());
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut s = stream;
            let (method, path, body) = read_http_request(&mut s);
            if method.is_empty() {
                continue;
            }
            if path == "/__shutdown" {
                send_http_json(&mut s, 200, "{}");
                break;
            }
            let (code, resp_body) = handler(&method, &path, &body);
            send_http_json(&mut s, code, &resp_body);
        }
    });
    (url, handle)
}

fn shutdown_mock_gateway(url: &str, handle: std::thread::JoinHandle<()>) {
    let _ = Command::new("curl")
        .args(["-sS", "--noproxy", "*", &format!("{url}/__shutdown")])
        .output();
    let _ = handle.join();
}

#[test]
fn nothing_to_do_leaves_no_active_lease_and_marks_auto_noop() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap();
    env.transcript("nouser-only", &[planner("no user turn here")], Duration::from_secs(3600));
    env.index(&[("nouser-only", repo, "")]);

    let prep = env.json(&["consolidate", "prepare", "--cwd", repo], None);
    assert_eq!(prep["nothing_to_do"], json!(true), "{prep}");
    assert_eq!(prep["lease_acquired"], json!(false), "{prep}");
    assert_eq!(prep["auto_noop_marked"], json!(1), "{prep}");
    assert!(prep["staging_dir"].is_null());

    let conn = Connection::open(env.memory_root().join("state.db")).unwrap();
    let runs: i64 = conn.query_row("SELECT COUNT(*) FROM consolidation_runs", [], |r| r.get(0)).unwrap();
    assert_eq!(runs, 0, "no lease row should exist");
    let (st, cat): (String, Option<String>) = conn
        .query_row(
            "SELECT status, consolidated_at FROM sessions WHERE conversation_id = 'nouser-only'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(st, "noop");
    assert!(cat.is_some(), "auto_noop session must have consolidated_at set");
}

#[test]
fn gateway_run_phase2_scoped_patch_retry_truncation_and_auto_e2e() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap();
    let repo_id = env.repo_id();
    env.transcript("s-gw", &[user("Use offline cargo"), planner("Always run cargo --offline")], Duration::from_secs(3600));
    env.index(&[("s-gw", repo, "")]);

    // Pre-seed legacy V1 MEMORY.md + valid memory_summary.md so Codex V2 cleans up MEMORY.md and updates summaries.
    let proj_dir = env.memory_root().join("projects").join(&repo_id);
    fs::create_dir_all(proj_dir.join("rollout_summaries")).unwrap();
    let global_dir = env.memory_root().join("global");
    fs::create_dir_all(global_dir.join("rollout_summaries")).unwrap();
    fs::write(global_dir.join("MEMORY.md"), "# Legacy V1\n- obsolete\n").unwrap();
    fs::write(global_dir.join("memory_summary.md"), "v1\n\n## User Profile\nDev\n\n## User preferences\n- concise\n\n## General Tips\n- check logs\n\n## What's in Memory\n- style\n").unwrap();
    fs::write(proj_dir.join("MEMORY.md"), "# Legacy V1\n- remove me\n").unwrap();
    fs::write(proj_dir.join("memory_summary.md"), "v1\n\n## User Profile\nRepo\n\n## User preferences\n- rust\n\n## General Tips\n- test\n\n## What's in Memory\n- build\n").unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "agy-memory"][..],
        &["config", "user.email", "agy-memory@local"][..],
        &["add", "-A"][..],
        &["commit", "-q", "-m", "baseline"][..],
    ] {
        assert!(Command::new("git").arg("-C").arg(env.memory_root()).args(args).status().unwrap().success());
    }

    let p2_calls = Arc::new(Mutex::new(0usize));
    let p2_calls_srv = Arc::clone(&p2_calls);
    let saw_retry_feedback = Arc::new(Mutex::new(false));
    let saw_retry_srv = Arc::clone(&saw_retry_feedback);
    let truncate_mode = Arc::new(Mutex::new(false));
    let truncate_srv = Arc::clone(&truncate_mode);
    let repo_id_srv = repo_id.clone();

    let (gw_url, handle) = start_mock_gateway(move |method, path, body| {
        if method == "GET" && path == "/healthz" {
            return (200, "{}".into());
        }
        if method == "GET" && path == "/v1/models" {
            return (200, r#"{"data":[{"id":"mock-model","protocol":"openai_chat"}]}"#.into());
        }
        if method == "POST" && path == "/v1/chat/completions" {
            let req: Value = serde_json::from_str(body).unwrap_or_default();
            if *truncate_srv.lock().unwrap() {
                return (
                    200,
                    json!({
                        "choices": [{"finish_reason": "length", "message": {"content": "{\"memory_summary\":\"v1"}}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 10}
                    })
                    .to_string(),
                );
            }
            if req.get("tools").is_some() {
                let msgs = req["messages"].as_array().cloned().unwrap_or_default();
                let first_user = msgs
                    .iter()
                    .find(|m| m["role"] == "user")
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");
                if first_user.contains("# Phase 2 Scope Consolidation: `global`") {
                    let mut n = p2_calls_srv.lock().unwrap();
                    *n += 1;
                    let turn = *n;
                    if turn == 1 {
                        // Turn 1: intentionally write an invalid summary (missing headings) to verify validation self-correction!
                        return (
                            200,
                            json!({
                                "choices": [{
                                    "finish_reason": "tool_calls",
                                    "message": {
                                        "content": null,
                                        "tool_calls": [{
                                            "id": "call_1",
                                            "type": "function",
                                            "function": {
                                                "name": "write_memory_summary",
                                                "arguments": json!({
                                                    "scope": "global",
                                                    "content": "v1\nmissing required headings"
                                                }).to_string()
                                            }
                                        }]
                                    }
                                }],
                                "usage": {"prompt_tokens": 20, "completion_tokens": 10}
                            })
                            .to_string(),
                        );
                    }
                    let tool_msg = msgs
                        .iter()
                        .rev()
                        .find(|m| m["role"] == "tool")
                        .and_then(|m| m["content"].as_str())
                        .unwrap_or("");
                    if tool_msg.contains("missing required heading") {
                        *saw_retry_srv.lock().unwrap() = true;
                    }
                    return (
                        200,
                        json!({
                            "choices": [{
                                "finish_reason": "tool_calls",
                                "message": {
                                    "content": null,
                                    "tool_calls": [{
                                        "id": "call_2a",
                                        "type": "function",
                                        "function": {
                                            "name": "write_memory_summary",
                                            "arguments": json!({
                                                "scope": "global",
                                                "content": "v1\n\n## User Profile\nDev\n\n## User preferences\n- Always offline cargo\n\n## General Tips\n- concise\n\n## What's in Memory\n- style\n"
                                            }).to_string()
                                        }
                                    }]
                                }
                            }],
                            "usage": {"prompt_tokens": 50, "completion_tokens": 25}
                        })
                        .to_string(),
                    );
                }
                return (
                    200,
                    json!({
                        "choices": [{
                            "finish_reason": "tool_calls",
                            "message": {
                                "content": null,
                                "tool_calls": [{
                                    "id": "call_2b",
                                    "type": "function",
                                    "function": {
                                        "name": "write_memory_summary",
                                        "arguments": json!({
                                            "scope": repo_id_srv,
                                            "content": "v1\n\n## User Profile\nRepo\n\n## User preferences\n- Offline cargo\n\n## General Tips\n- Run tests offline (`cargo --offline`)\n\n## What's in Memory\n- build\n"
                                        }).to_string()
                                    }
                                }]
                            }
                        }],
                        "usage": {"prompt_tokens": 30, "completion_tokens": 25}
                    })
                    .to_string(),
                );
            }
            // Phase 1 response.
            let p1 = json!({
                "rollout_slug": "offline-cargo",
                "rollout_summary": "# Offline Cargo\nAlways run cargo --offline.",
                "raw_memory": "- Use cargo --offline",
                "global_raw_memory": "- Prefer offline builds"
            });
            return (
                200,
                json!({
                    "choices": [{"finish_reason": "stop", "message": {"content": p1.to_string()}}],
                    "usage": {"prompt_tokens": 30, "completion_tokens": 20}
                })
                .to_string(),
            );
        }
        (404, "{}".into())
    });

    let gw_env = [
        ("AGY_MEMORY_PHASE1_BACKEND", "gateway"),
        ("AGY_MEMORY_PHASE1_GATEWAY_URL", gw_url.as_str()),
        ("AGY_MEMORY_PHASE1_GATEWAY_MODEL", "mock-model"),
        ("AGY_MEMORY_PHASE1_GATEWAY_PROTOCOL", "openai_chat"),
    ];
    let auto = env.json_with_env(&["consolidate", "auto", "--cwd", repo], None, &gw_env);
    assert_eq!(auto["status"], json!("finished"), "{auto}");
    assert_eq!(auto["phase2"]["retries_used"], json!(1), "{auto}");
    assert!(*saw_retry_feedback.lock().unwrap(), "tool result must report exact validation feedback on retry");
    assert!(!global_dir.join("MEMORY.md").exists(), "legacy global/MEMORY.md must be removed in Codex V2");
    assert!(!proj_dir.join("MEMORY.md").exists(), "legacy project MEMORY.md must be removed in Codex V2");
    let g_sum = fs::read_to_string(global_dir.join("memory_summary.md")).unwrap();
    assert!(g_sum.contains("Always offline cargo"), "{g_sum}");
    let p_sum = fs::read_to_string(proj_dir.join("memory_summary.md")).unwrap();
    assert!(p_sum.contains("cargo --offline"), "{p_sum}");

    // Test truncation rejection on standalone run-phase2 triggers safe subagent fallback (valid=false, reason contains "truncated") and fail cleans up lease.
    *truncate_mode.lock().unwrap() = true;
    env.transcript("s-trunc", &[user("Trigger truncation"), planner("resp")], Duration::from_secs(3600));
    env.index(&[("s-trunc", repo, "")]);
    let prep_t = env.json_with_env(&["consolidate", "prepare", "--cwd", repo], None, &gw_env);
    let run_t = prep_t["run_id"].as_str().unwrap();
    let res_t = PathBuf::from(prep_t["staging_dir"].as_str().unwrap()).join("phase1_results.json");
    fs::write(
        &res_t,
        json!([{"conversation_id":"s-trunc","status":"ok","rollout_slug":"trunc","rollout_summary":"sum","raw_memory":"mem"}]).to_string(),
    )
    .unwrap();
    env.json_with_env(&["consolidate", "apply-phase1", "--run-id", run_t, "--input", res_t.to_str().unwrap()], None, &gw_env);
    let p2_bad = env.json_with_env(&["consolidate", "run-phase2", "--run-id", run_t], None, &gw_env);
    assert_eq!(p2_bad["executed"], json!(false), "{p2_bad}");
    assert_eq!(p2_bad["valid"], json!(false), "{p2_bad}");
    assert_eq!(p2_bad["fallback"], json!("subagent"), "{p2_bad}");
    assert!(
        p2_bad["reason"].as_str().unwrap_or("").contains("truncated"),
        "truncated phase2 output must report truncation reason: {p2_bad}"
    );
    env.json(&["consolidate", "fail", "--run-id", run_t, "--reason", "cleanup"], None);

    shutdown_mock_gateway(&gw_url, handle);
}

#[test]
fn note_forget_reset_and_fail_rollback_e2e() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap();
    let repo_id = env.repo_id();

    // 1. note add (arg + stdin), list, rm, traversal reject.
    let added = env.json(&["note", "add", "--slug", "My Pref", "--content", "Always use offline cargo"], None);
    let fname = added["filename"].as_str().unwrap().to_string();
    let added_stdin = env.json(&["note", "add", "--slug", "From Stdin"], Some("Prefer concise diffs\n"));
    let fname2 = added_stdin["filename"].as_str().unwrap().to_string();
    let listed = env.json(&["note", "list"], None);
    assert_eq!(listed["count"], json!(2), "{listed}");
    let bad_rm = env.run(&["note", "rm", "../escape.md"], None);
    assert!(!bad_rm.status.success());
    let rm_ok = env.json(&["note", "rm", &fname], None);
    assert_eq!(rm_ok["removed"], json!(true));
    let _ = env.json(&["note", "rm", &fname2], None);

    // 2. Seed a consolidated run, then test forget (--dry-run + real).
    env.transcript("s-fgt", &[user("Remember SECRET_TOPIC_ZZZ"), planner("Noted SECRET_TOPIC_ZZZ")], Duration::from_secs(3600));
    env.index(&[("s-fgt", repo, "")]);
    let prep = env.json(&["consolidate", "prepare", "--cwd", repo], None);
    let run_id = prep["run_id"].as_str().unwrap().to_string();
    let staging = PathBuf::from(prep["staging_dir"].as_str().unwrap());
    let res_path = staging.join("phase1_results.json");
    fs::write(
        &res_path,
        json!([{
            "conversation_id": "s-fgt",
            "status": "ok",
            "rollout_slug": "zzz-slug",
            "rollout_summary": "Details about SECRET_TOPIC_ZZZ",
            "raw_memory": "- SECRET_TOPIC_ZZZ fact",
            "global_raw_memory": "- global SECRET_TOPIC_ZZZ"
        }])
        .to_string(),
    )
    .unwrap();
    env.json(&["consolidate", "apply-phase1", "--run-id", &run_id, "--input", res_path.to_str().unwrap()], None);
    let proj_dir = env.memory_root().join("projects").join(&repo_id);
    fs::write(env.memory_root().join("global/memory_summary.md"), "v1\n\n## User Profile\nDev\n\n## User preferences\n- p\n\n## General Tips\n- t\n\n## What's in Memory\n- z\n").unwrap();
    fs::write(proj_dir.join("memory_summary.md"), "v1\n\n## User Profile\nRepo\n\n## User preferences\n- p\n\n## General Tips\n- t\n\n## What's in Memory\n- z\n").unwrap();
    let mut fin_args = vec!["consolidate", "finalize", "--run-id", &run_id];
    if env.engram_bin.is_none() {
        fin_args.push("--no-engram-sync");
    }
    env.json(&fin_args, None);

    // Dry run must NOT delete anything.
    let dry = env.json(&["forget", "--session", "s-fgt", "--dry-run"], None);
    assert_eq!(dry["dry_run"], json!(true));
    assert_eq!(dry["matched_sessions"], json!(["s-fgt"]));
    assert_eq!(dry["matched_rollouts"].as_array().unwrap().len(), 2);
    assert_eq!(dry["deleted_sessions"], json!(0));

    // Real forget deletes stage1, session, rollouts, and Engram observations.
    let real = env.json(&["forget", "--query", "SECRET_TOPIC_ZZZ"], None);
    assert_eq!(real["deleted_sessions"], json!(1), "{real}");
    assert_eq!(real["deleted_stage1"], json!(2), "{real}");
    assert_eq!(real["deleted_rollouts"].as_array().unwrap().len(), 2, "{real}");
    if env.engram_bin.is_some() {
        assert!(!real["deleted_engram_ids"].as_array().unwrap().is_empty(), "{real}");
    }

    // 3. Test decoupled Phase 1/2 rollback: fail preserves committed stage1_outputs and restores SummarySnapshots.
    env.transcript("s-fail", &[user("Do fail test"), planner("ok")], Duration::from_secs(3600));
    env.index(&[("s-fail", repo, "")]);
    let prep_f = env.json(&["consolidate", "prepare", "--cwd", repo], None);
    let run_f = prep_f["run_id"].as_str().unwrap().to_string();
    let staging_f = PathBuf::from(prep_f["staging_dir"].as_str().unwrap());
    let res_f = staging_f.join("phase1_results.json");
    fs::write(
        &res_f,
        json!([{"conversation_id":"s-fail","status":"ok","rollout_slug":"fail-s","rollout_summary":"sum","raw_memory":"mem"}]).to_string(),
    )
    .unwrap();
    env.json(&["consolidate", "apply-phase1", "--run-id", &run_f, "--input", res_f.to_str().unwrap()], None);
    let pre_fail_proj_sum = fs::read_to_string(proj_dir.join("memory_summary.md")).unwrap();
    fs::write(proj_dir.join("memory_summary.md"), "corrupted by phase2\n").unwrap();
    let fail_res = env.json(&["consolidate", "fail", "--run-id", &run_f, "--reason", "test rollback"], None);
    assert_eq!(fail_res["stage1_deleted"], json!(0), "{fail_res}");
    assert_eq!(fail_res["stage1_preserved"], json!(true), "{fail_res}");
    assert_eq!(fail_res["summaries_restored"], json!(true), "{fail_res}");
    assert_eq!(
        fs::read_to_string(proj_dir.join("memory_summary.md")).unwrap(),
        pre_fail_proj_sum,
        "fail must restore memory_summary.md from SummarySnapshots"
    );

    // 4. Test reset requires --yes, then wipes scope and resets git to 1 commit.
    let no_yes = env.run(&["reset", "--scope", "global"], None);
    assert!(!no_yes.status.success(), "reset without --yes must fail");
    let rst = env.json(&["reset", "--scope", "all", "--yes"], None);
    assert_eq!(rst["ok"], json!(true), "{rst}");
    assert!(!env.memory_root().join("global/memory_summary.md").exists());
    assert!(!proj_dir.exists());
    let commits = String::from_utf8_lossy(
        &Command::new("git").arg("-C").arg(env.memory_root()).args(["rev-list", "--count", "HEAD"]).output().unwrap().stdout,
    )
    .trim()
    .to_string();
    assert_eq!(commits, "1", "reset must leave single-commit baseline");
}

#[test]
fn gateway_default_openai_responses_phase1_retry_and_phase2_auto_e2e() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap();
    let repo_id = env.repo_id();
    env.transcript(
        "s-resp",
        &[user("Record pyflux3 commit 9aeab62"), planner("Recorded pyflux3 fsdp-rl-clean 9aeab62 (167 passed)")],
        Duration::from_secs(3600),
    );
    env.index(&[("s-resp", repo, "")]);

    let p1_calls = Arc::new(Mutex::new(0usize));
    let p1_calls_srv = Arc::clone(&p1_calls);
    let saw_retry_tokens = Arc::new(Mutex::new(false));
    let saw_retry_tokens_srv = Arc::clone(&saw_retry_tokens);
    let repo_id_srv = repo_id.clone();

    let (gw_url, handle) = start_mock_gateway(move |method, path, body| {
        if method == "GET" && path == "/healthz" {
            return (200, "{}".into());
        }
        if method == "GET" && path == "/v1/models" {
            return (200, r#"{"data":[{"id":"DeepSeek-V4.1-Flash-mock","protocol":"anthropic_messages"}]}"#.into());
        }
        if method == "POST" && path == "/v1/responses" {
            let req: Value = serde_json::from_str(body).unwrap_or_default();
            let schema_name = req["text"]["format"]["name"].as_str().unwrap_or("");
            if schema_name == "phase1_output" {
                assert_eq!(req["text"]["format"]["strict"], json!(true), "Phase 1 must send strict json_schema: {req}");
                let mut n = p1_calls_srv.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    // First attempt truncates -> run_phase1 must retry once with higher max_output_tokens.
                    return (
                        200,
                        json!({
                            "status": "incomplete",
                            "incomplete_details": {"reason": "max_output_tokens"},
                            "output": [],
                            "usage": {"input_tokens": 50, "output_tokens": 8192}
                        })
                        .to_string(),
                    );
                }
                if req["max_output_tokens"].as_u64() == Some(12_288) {
                    *saw_retry_tokens_srv.lock().unwrap() = true;
                }
                let p1_json = json!({
                    "rollout_slug": "pyflux3-wait-dataset",
                    "rollout_summary": "# pyflux3 wait dataset\nCommit `9aeab62`, 167 passed.",
                    "global_raw_memory": ""
                })
                .to_string();
                let sse = format!(
                    "data: {}\n\ndata: {}\n\n",
                    json!({"type": "response.output_text.delta", "delta": p1_json}),
                    json!({
                        "type": "response.completed",
                        "response": {
                            "status": "completed",
                            "usage": {"input_tokens": 60, "input_tokens_details": {"cached_tokens": 16}, "output_tokens": 40}
                        }
                    })
                );
                return (200, sse);
            }
            if req.get("tools").and_then(Value::as_array).is_some() {
                let first_user = req["input"][0]["content"].as_str().unwrap_or("");
                let (cid, scope, content) = if first_user.contains("# Phase 2 Scope Consolidation: `global`") {
                    (
                        "fc_g",
                        "global".to_string(),
                        "v1\n\n## User Profile\nDev\n\n## User preferences\n- concise\n\n## General Tips\n- test\n\n## What's in Memory\n- global\n",
                    )
                } else {
                    (
                        "fc_p",
                        repo_id_srv.clone(),
                        "v1\n\n## User Profile\nRepo\n\n## User preferences\n- tests\n\n## General Tips\n- check pyflux3\n\n## What's in Memory\n- feed-model (pyflux3): 9aeab62\n",
                    )
                };
                return (
                    200,
                    json!({
                        "status": "completed",
                        "output": [{
                            "type": "function_call",
                            "call_id": cid,
                            "name": "write_memory_summary",
                            "arguments": json!({
                                "scope": scope,
                                "content": content
                            }).to_string()
                        }],
                        "usage": {"input_tokens": 100, "output_tokens": 80}
                    })
                    .to_string(),
                );
            }
        }
        (404, format!("unexpected {method} {path}"))
    });

    // Do NOT set AGY_MEMORY_PHASE1_GATEWAY_PROTOCOL: must default to `openai_responses`!
    let gw_env = [
        ("AGY_MEMORY_PHASE1_BACKEND", "gateway"),
        ("AGY_MEMORY_PHASE1_GATEWAY_URL", gw_url.as_str()),
        ("AGY_MEMORY_PHASE1_GATEWAY_MODEL", "DeepSeek-V4.1-Flash-mock"),
    ];
    let auto = env.json_with_env(&["consolidate", "auto", "--cwd", repo], None, &gw_env);
    assert_eq!(auto["status"], json!("finished"), "{auto}");
    assert_eq!(auto["phase1"]["protocol"], json!("openai_responses"), "{auto}");
    assert_eq!(auto["phase1"]["retries_used"], json!(1), "{auto}");
    assert_eq!(auto["phase2"]["protocol"], json!("openai_responses"), "{auto}");
    assert!(*saw_retry_tokens.lock().unwrap(), "Phase 1 truncation retry must raise max_output_tokens to 12288");

    shutdown_mock_gateway(&gw_url, handle);
}

#[test]
fn phase2_graduated_truncation_retry_and_dormant_v1_cleanup_e2e() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap();
    let repo_id = env.repo_id();
    env.transcript(
        "s-v2",
        &[user("Keep Codex V2 summary concise"), planner("Aligned to Codex V2 without MEMORY.md")],
        Duration::from_secs(3600),
    );
    env.index(&[("s-v2", repo, "")]);

    // Seed a dormant repo with obsolete V1 files (`raw_memories.md` + `MEMORY.md`) and no summary.
    let dormant = env.memory_root().join("projects/dormant__11112222");
    fs::create_dir_all(&dormant).unwrap();
    fs::write(dormant.join("raw_memories.md"), "legacy raw\n").unwrap();
    fs::write(dormant.join("MEMORY.md"), "# Legacy V1\n").unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "agy-memory"][..],
        &["config", "user.email", "agy-memory@local"][..],
        &["add", "-A"][..],
        &["commit", "-q", "-m", "legacy v1 baseline"][..],
    ] {
        assert!(Command::new("git").arg("-C").arg(env.memory_root()).args(args).status().unwrap().success());
    }

    type Phase2Attempt = (Option<u64>, Option<String>);
    let p2_attempts: Arc<Mutex<Vec<Phase2Attempt>>> = Arc::new(Mutex::new(Vec::new()));
    let p2_attempts_srv = Arc::clone(&p2_attempts);
    let trunc_count = Arc::new(Mutex::new(0usize));
    let trunc_srv = Arc::clone(&trunc_count);
    let repo_id_srv = repo_id.clone();

    let (gw_url, handle) = start_mock_gateway(move |method, path, body| {
        if method == "GET" && path == "/healthz" {
            return (200, "{}".into());
        }
        if method == "GET" && path == "/v1/models" {
            return (200, r#"{"data":[{"id":"mock-v2","protocol":"openai_responses"}]}"#.into());
        }
        if method == "POST" && path == "/v1/responses" {
            let req: Value = serde_json::from_str(body).unwrap_or_default();
            let schema_name = req["text"]["format"]["name"].as_str().unwrap_or("");
            if schema_name == "phase1_output" {
                let out = json!({
                    "rollout_slug": "codex-v2-align",
                    "rollout_summary": "# Codex V2 Alignment\nDropped MEMORY.md; kept memory_summary.md.",
                    "global_raw_memory": ""
                })
                .to_string();
                return (
                    200,
                    json!({
                        "status": "completed",
                        "output_text": out,
                        "usage": {"input_tokens": 40, "output_tokens": 25}
                    })
                    .to_string(),
                );
            }
            if req.get("tools").and_then(Value::as_array).is_some() {
                let first_user = req["input"][0]["content"].as_str().unwrap_or("");
                assert!(
                    !first_user.contains("# Phase 2 Scope Consolidation: `dormant__11112222`"),
                    "dormant V1 cleanup must not mark dormant repo dirty for Phase 2: {first_user}"
                );
                if first_user.contains("# Phase 2 Scope Consolidation: `global`") {
                    return (
                        200,
                        json!({
                            "status": "completed",
                            "output": [{
                                "type": "function_call",
                                "call_id": "fc_g",
                                "name": "write_memory_summary",
                                "arguments": json!({
                                    "scope": "global",
                                    "content": "v1\n\n## User Profile\nDev\n\n## User preferences\n- Codex V2\n\n## General Tips\n- Concise summary\n\n## What's in Memory\n- global\n"
                                }).to_string()
                            }],
                            "usage": {"input_tokens": 50, "output_tokens": 25}
                        })
                        .to_string(),
                    );
                }
                let max_out = req["max_output_tokens"].as_u64();
                let effort = req.pointer("/reasoning/effort").and_then(Value::as_str).map(str::to_string);
                p2_attempts_srv.lock().unwrap().push((max_out, effort));

                let mut n = trunc_srv.lock().unwrap();
                *n += 1;
                if *n <= 2 {
                    // First two attempts truncate -> attempt 1 retries with effort=low & 65536,
                    // attempt 2 sets disable_thinking=true (OpenAI Responses sends reasoning.effort="low") & 65536.
                    return (
                        200,
                        json!({
                            "status": "incomplete",
                            "incomplete_details": {"reason": "max_output_tokens"},
                            "output": [],
                            "usage": {"input_tokens": 80, "output_tokens": 32768}
                        })
                        .to_string(),
                    );
                }
                return (
                    200,
                    json!({
                        "status": "completed",
                        "output": [{
                            "type": "function_call",
                            "call_id": "fc_p",
                            "name": "write_memory_summary",
                            "arguments": json!({
                                "scope": repo_id_srv,
                                "content": "v1\n\n## User Profile\nDev\n\n## User preferences\n- Codex V2\n\n## General Tips\n- Concise summary\n\n## What's in Memory\n- codex-v2\n"
                            }).to_string()
                        }],
                        "usage": {"input_tokens": 80, "output_tokens": 40}
                    })
                    .to_string(),
                );
            }
        }
        (404, format!("unexpected {method} {path}"))
    });

    let gw_env = [
        ("AGY_MEMORY_PHASE1_BACKEND", "gateway"),
        ("AGY_MEMORY_PHASE1_GATEWAY_URL", gw_url.as_str()),
        ("AGY_MEMORY_PHASE1_GATEWAY_MODEL", "mock-v2"),
        ("AGY_MEMORY_PHASE1_GATEWAY_PROTOCOL", "openai_responses"),
    ];
    let auto = env.json_with_env(&["consolidate", "auto", "--cwd", repo], None, &gw_env);
    assert_eq!(auto["status"], json!("finished"), "{auto}");
    assert!(!dormant.join("raw_memories.md").exists(), "dormant legacy raw_memories.md cleaned");
    assert!(!dormant.join("MEMORY.md").exists(), "dormant legacy MEMORY.md cleaned");
    assert!(!dormant.join("memory_summary.md").exists(), "dormant repo must not be forced into Phase 2 INIT");

    let attempts = p2_attempts.lock().unwrap().clone();
    assert_eq!(attempts.len(), 3, "{attempts:?}");
    assert_eq!(attempts[0].0, Some(32_768));
    assert_eq!(attempts[0].1.as_deref(), Some("medium"));
    assert_eq!(attempts[1].0, Some(65_536));
    assert_eq!(attempts[1].1.as_deref(), Some("low"));
    assert_eq!(attempts[2].0, Some(65_536));
    assert_eq!(
        attempts[2].1.as_deref(),
        Some("low"),
        "OpenAI Responses sends reasoning.effort=\"low\" when disable_thinking=true"
    );

    shutdown_mock_gateway(&gw_url, handle);
}

// ------------------------------------------------------------ Wave 3 Codex V2 E2E tests

#[test]
fn mcp_memory_tools_heat_and_traversal_symlink_rejection_e2e() {
    let env = Env::new();
    let repo_id = env.repo_id();

    let global_dir = env.memory_root().join("global");
    let proj_rollouts = env.memory_root().join("projects").join(&repo_id).join("rollout_summaries");
    fs::create_dir_all(global_dir.join("rollout_summaries")).unwrap();
    fs::create_dir_all(&proj_rollouts).unwrap();

    fs::write(
        global_dir.join("memory_summary.md"),
        "v1\n\n## User Profile\nDev\n\n## User preferences\n- Offline builds\n\n## General Tips\n- Use rg\n\n## What's in Memory\n- global\n",
    )
    .unwrap();
    let rollout_rel = format!("projects/{repo_id}/rollout_summaries/2026-12-25_v2-tools-Ab12.md");
    fs::write(
        env.memory_root().join(&rollout_rel),
        "thread_id: t-v2\nupdated_at: 2026-12-25T00:00:00Z\n\nLine1: Flux-Engine\nLine2: bridge\nLine3: Memory_Kernel!\n",
    )
    .unwrap();

    // Plant an outside secret file and symlink inside memory root to verify strict symlink rejection.
    let outside = env.home.join("outside-secret.md");
    fs::write(&outside, "TOP_SECRET_OUTSIDE_DATA\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, global_dir.join("rollout_summaries/evil-link.md")).unwrap();

    let rpc_batch = |requests: &[Value]| -> Vec<Value> {
        let mut stdin_buf = String::new();
        for req in requests {
            stdin_buf.push_str(&serde_json::to_string(req).unwrap());
            stdin_buf.push('\n');
        }
        let out = env.run(&["mcp-ui"], Some(&stdin_buf));
        assert!(out.status.success(), "mcp-ui stderr={}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };

    let resps = rpc_batch(&[
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"memory_list","arguments":{"path":"global/rollout_summaries"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_read","arguments":{"path":rollout_rel,"line_offset":4,"max_lines":3}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_search","arguments":{"queries":["flux engine","memory kernel"],"match_mode":{"all_within_lines":{"line_count":3}},"case_sensitive":false,"normalized":true}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"memory_add_note","arguments":{"slug":"v2-pref","note":"Prefer concise Chinese output; secret sk-abcdefghijklmnopqrstuvwxyz123456"}}}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"memory_read","arguments":{"path":"../outside-secret.md"}}}),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"memory_read","arguments":{"path":"global/rollout_summaries/evil-link.md"}}}),
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"memory_search","arguments":{"queries":["TOP_SECRET_OUTSIDE_DATA"]}}}),
    ]);

    // 1. memory_list skips symlinks
    assert!(resps[0]["result"]["isError"].is_null(), "{}", resps[0]);
    assert_eq!(resps[0]["result"]["structuredContent"]["entries"], json!([]));

    // 2. memory_read returns requested lines
    assert!(resps[1]["result"]["isError"].is_null(), "{}", resps[1]);
    assert!(resps[1]["result"]["structuredContent"]["content"].as_str().unwrap().contains("Flux-Engine"));

    // 3. memory_search all_within_lines + normalized matches rollout
    assert!(resps[2]["result"]["isError"].is_null(), "{}", resps[2]);
    let matches = resps[2]["result"]["structuredContent"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1, "{}", resps[2]);
    assert_eq!(matches[0]["path"], rollout_rel);

    // 4. memory_add_note writes redacted ad-hoc note
    assert!(resps[3]["result"]["isError"].is_null(), "{}", resps[3]);
    let note_rel = resps[3]["result"]["structuredContent"]["path"].as_str().unwrap();
    let note_body = fs::read_to_string(env.memory_root().join(note_rel)).unwrap();
    assert!(note_body.contains("[REDACTED_SECRET]"), "{note_body}");
    assert!(!note_body.contains("sk-abcdefghijklmnopqrstuvwxyz"), "{note_body}");

    // 5. Traversal & symlink reads are rejected; symlink targets are never indexed by search
    assert_eq!(resps[4]["result"]["isError"], true, "traversal must be rejected");
    assert_eq!(resps[5]["result"]["isError"], true, "symlink read must be rejected");
    assert_eq!(resps[6]["result"]["structuredContent"]["matches"], json!([]));

    // 6. Direct recall heat recorded in state.db memory_usage (1 from read + 1 from search = 2)
    let conn = Connection::open(env.memory_root().join("state.db")).unwrap();
    let (count, scope): (i64, Option<String>) = conn
        .query_row(
            "SELECT usage_count, repo_id FROM memory_usage WHERE item_key = ?1",
            [format!("file:{rollout_rel}")],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(count, 2);
    assert_eq!(scope.as_deref(), Some(repo_id.as_str()));
}

#[test]
fn phase2_workspace_multiturn_self_correction_and_no_changes_scopes_e2e() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap();
    let repo_id = env.repo_id();

    // Seed a valid global summary baseline + git repo so global can be legitimately skipped via no_changes_scopes.
    let global_dir = env.memory_root().join("global");
    fs::create_dir_all(global_dir.join("rollout_summaries")).unwrap();
    let valid_global = "v1\n\n## User Profile\nDev\n\n## User preferences\n- Keep concise\n\n## General Tips\n- Verify offline\n\n## What's in Memory\n- baseline\n";
    fs::write(global_dir.join("memory_summary.md"), valid_global).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "agy-memory"][..],
        &["config", "user.email", "agy-memory@local"][..],
        &["add", "-A"][..],
        &["commit", "-q", "-m", "seed global"][..],
    ] {
        assert!(Command::new("git").arg("-C").arg(env.memory_root()).args(args).status().unwrap().success());
    }

    env.transcript(
        "s-multi",
        &[user("Migrate worker pool to async"), planner("Migrated worker pool and verified tests")],
        Duration::from_secs(3600),
    );
    env.index(&[("s-multi", repo, "")]);

    let p2_turn = Arc::new(Mutex::new(0usize));
    let p2_turn_srv = Arc::clone(&p2_turn);
    let saw_read_diff = Arc::new(Mutex::new(false));
    let saw_read_diff_srv = Arc::clone(&saw_read_diff);
    let saw_validation_feedback = Arc::new(Mutex::new(false));
    let saw_validation_srv = Arc::clone(&saw_validation_feedback);
    let repo_id_srv = repo_id.clone();

    let (gw_url, handle) = start_mock_gateway(move |method, path, body| {
        if method == "GET" && path == "/healthz" {
            return (200, "{}".into());
        }
        if method == "GET" && path == "/v1/models" {
            return (200, r#"{"data":[{"id":"multiturn-model","protocol":"openai_responses"}]}"#.into());
        }
        if method == "POST" && path == "/v1/responses" {
            let req: Value = serde_json::from_str(body).unwrap_or_default();
            if req.pointer("/text/format/name").and_then(Value::as_str) == Some("phase1_output") {
                let p1 = json!({
                    "rollout_slug": "worker-pool-async",
                    "rollout_summary": "# Worker Pool Async\nMigrated worker pool cleanly.",
                    "global_raw_memory": ""
                });
                return (
                    200,
                    json!({
                        "status": "completed",
                        "output_text": p1.to_string(),
                        "usage": {"input_tokens": 30, "output_tokens": 20}
                    })
                    .to_string(),
                );
            }
            if req.get("tools").and_then(Value::as_array).is_some() {
                let input_items = req["input"].as_array().cloned().unwrap_or_default();
                let first_user = input_items
                    .first()
                    .and_then(|it| it["content"].as_str())
                    .unwrap_or("");
                if first_user.contains("# Phase 2 Scope Consolidation: `global`") {
                    // Global scope is valid and unchanged: mark via no_changes_scopes.
                    return (
                        200,
                        json!({
                            "status": "completed",
                            "output": [{
                                "type": "function_call",
                                "call_id": "fc_g_noop",
                                "name": "finish_consolidation",
                                "arguments": json!({
                                    "summary": "Global unchanged.",
                                    "no_changes_scopes": ["global"]
                                }).to_string()
                            }],
                            "usage": {"input_tokens": 40, "output_tokens": 15}
                        })
                        .to_string(),
                    );
                }
                let mut t = p2_turn_srv.lock().unwrap();
                *t += 1;
                let turn = *t;
                if turn == 1 {
                    // Turn 1: inspect workspace diff via memory_read
                    return (
                        200,
                        json!({
                            "status": "completed",
                            "output": [{
                                "type": "function_call",
                                "call_id": "fc_read_diff",
                                "name": "memory_read",
                                "arguments": json!({"path": "phase2_workspace_diff.md"}).to_string()
                            }],
                            "usage": {"input_tokens": 60, "output_tokens": 15}
                        })
                        .to_string(),
                    );
                }
                if turn == 2 {
                    let read_out = input_items
                        .iter()
                        .rev()
                        .find(|it| it["type"] == "function_call_output")
                        .and_then(|it| it["output"].as_str())
                        .unwrap_or("");
                    if read_out.contains("worker_pool_async") {
                        *saw_read_diff_srv.lock().unwrap() = true;
                    }
                    // Turn 2: intentionally write invalid summary (missing headings + fabricated rollout citation)
                    return (
                        200,
                        json!({
                            "status": "completed",
                            "output": [{
                                "type": "function_call",
                                "call_id": "fc_bad_write",
                                "name": "write_memory_summary",
                                "arguments": json!({
                                    "scope": repo_id_srv,
                                    "content": "v1\n- rollout_summaries/does-not-exist.md\n"
                                }).to_string()
                            }],
                            "usage": {"input_tokens": 80, "output_tokens": 20}
                        })
                        .to_string(),
                    );
                }
                let fb_out = input_items
                    .iter()
                    .rev()
                    .find(|it| it["type"] == "function_call_output")
                    .and_then(|it| it["output"].as_str())
                    .unwrap_or("");
                if fb_out.contains("missing required heading") && fb_out.contains("bytes") {
                    *saw_validation_srv.lock().unwrap() = true;
                }
                // Turn 3: self-correct project summary (auto-completes this scope on valid write).
                return (
                    200,
                    json!({
                        "status": "completed",
                        "output": [{
                            "type": "function_call",
                            "call_id": "fc_good_write",
                            "name": "write_memory_summary",
                            "arguments": json!({
                                "scope": repo_id_srv,
                                "content": "v1\n\n## User Profile\nRepo\n\n## User preferences\n- Async workers\n\n## General Tips\n- Verify worker shutdown\n\n## What's in Memory\n- worker pool migration\n"
                            }).to_string()
                        }],
                        "usage": {"input_tokens": 90, "output_tokens": 50}
                    })
                    .to_string(),
                );
            }
        }
        (404, format!("unexpected {method} {path}"))
    });

    let gw_env = [
        ("AGY_MEMORY_PHASE1_BACKEND", "gateway"),
        ("AGY_MEMORY_PHASE1_GATEWAY_URL", gw_url.as_str()),
        ("AGY_MEMORY_PHASE1_GATEWAY_MODEL", "multiturn-model"),
        ("AGY_MEMORY_PHASE1_GATEWAY_PROTOCOL", "openai_responses"),
    ];
    let auto = env.json_with_env(&["consolidate", "auto", "--cwd", repo], None, &gw_env);
    assert_eq!(auto["status"], json!("finished"), "{auto}");
    assert_eq!(auto["phase2"]["turns"], json!(4), "{auto}");
    assert_eq!(auto["phase2"]["retries_used"], json!(1), "{auto}");
    assert_eq!(auto["phase2"]["scopes_updated"], json!([repo_id]), "{auto}");
    assert!(*saw_read_diff.lock().unwrap(), "Turn 2 must see memory_read output of phase2_workspace_diff.md");
    assert!(*saw_validation_feedback.lock().unwrap(), "Turn 3 must receive exact validation error + metrics");
    assert_eq!(fs::read_to_string(global_dir.join("memory_summary.md")).unwrap(), valid_global);
    assert!(
        fs::read_to_string(env.memory_root().join("projects").join(&repo_id).join("memory_summary.md"))
            .unwrap()
            .contains("worker pool migration")
    );

    shutdown_mock_gateway(&gw_url, handle);
}

#[test]
fn decoupled_phase1_phase2_rollback_preserves_stage1_notes_and_delete_rollout_e2e() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap();
    let repo_id = env.repo_id();
    let proj_dir = env.memory_root().join("projects").join(&repo_id);

    // Run 1: establish a clean single-commit baseline with an initial rollout + valid summaries.
    env.transcript("s-base", &[user("Seed baseline"), planner("Done")], Duration::from_secs(3600));
    env.index(&[("s-base", repo, "")]);
    let p1 = env.json(&["consolidate", "prepare", "--cwd", repo], None);
    let r1 = p1["run_id"].as_str().unwrap().to_string();
    let res1 = PathBuf::from(p1["staging_dir"].as_str().unwrap()).join("phase1_results.json");
    fs::write(
        &res1,
        json!([{"conversation_id":"s-base","status":"ok","rollout_slug":"old-rollout","rollout_summary":"Old info","raw_memory":"- old"}]).to_string(),
    )
    .unwrap();
    env.json(&["consolidate", "apply-phase1", "--run-id", &r1, "--input", res1.to_str().unwrap()], None);
    let baseline_global = "v1\n\n## User Profile\nDev\n\n## User preferences\n- p\n\n## General Tips\n- t\n\n## What's in Memory\n- base\n";
    let baseline_proj = "v1\n\n## User Profile\nRepo\n\n## User preferences\n- p\n\n## General Tips\n- t\n\n## What's in Memory\n- base\n";
    fs::write(env.memory_root().join("global/memory_summary.md"), baseline_global).unwrap();
    fs::write(proj_dir.join("memory_summary.md"), baseline_proj).unwrap();
    env.json(&["consolidate", "finalize", "--run-id", &r1, "--no-engram-sync"], None);

    // Delete the committed old rollout via real `mcp-ui` `delete_rollout` (removing file + stage1 row, leaving git diff dirty), plus add an ad-hoc note!
    let old_rollout = fs::read_dir(proj_dir.join("rollout_summaries"))
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().contains("old_rollout"))
        .expect("old rollout file")
        .path();
    let old_rollout_rel = format!(
        "projects/{repo_id}/rollout_summaries/{}",
        old_rollout.file_name().unwrap().to_string_lossy()
    );
    let del_req = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "ui_mutate_handbook",
                "arguments": {
                    "action": "delete_rollout",
                    "rel_path": old_rollout_rel,
                    "also_soft_delete_engram": false
                }
            }
        })
    );
    let del_out = env.run(&["mcp-ui"], Some(&del_req));
    assert!(del_out.status.success(), "mcp-ui stderr={}", String::from_utf8_lossy(&del_out.stderr));
    let del_resp: Value = serde_json::from_str(String::from_utf8_lossy(&del_out.stdout).trim()).unwrap();
    assert_eq!(del_resp["result"]["structuredContent"]["ok"], json!(true), "{del_resp}");
    assert!(!old_rollout.exists());
    let note_added = env.json(&["note", "add", "--slug", "preserve-me", "--content", "Must survive Phase 2 rollback"], None);
    let note_path = env.memory_root().join("extensions/ad_hoc/notes").join(note_added["filename"].as_str().unwrap());
    assert!(note_path.is_file());

    // Run 2: apply-phase1 commits stage1_outputs + session watermark for s-new, then Phase 2 fails!
    env.transcript("s-new", &[user("New durable fact"), planner("Recorded")], Duration::from_secs(3600));
    env.index(&[("s-base", repo, ""), ("s-new", repo, "")]);
    let p2 = env.json(&["consolidate", "prepare", "--cwd", repo], None);
    let r2 = p2["run_id"].as_str().unwrap().to_string();
    let res2 = PathBuf::from(p2["staging_dir"].as_str().unwrap()).join("phase1_results.json");
    fs::write(
        &res2,
        json!([{"conversation_id":"s-new","status":"ok","rollout_slug":"new-fact","rollout_summary":"Durable fact","raw_memory":"- durable"}]).to_string(),
    )
    .unwrap();
    env.json(&["consolidate", "apply-phase1", "--run-id", &r2, "--input", res2.to_str().unwrap()], None);

    // Corrupt project summary and fail Phase 2.
    fs::write(proj_dir.join("memory_summary.md"), "v1\nbroken phase 2 edit\n").unwrap();
    let failed = env.json(&["consolidate", "fail", "--run-id", &r2, "--reason", "phase2 crash"], None);
    assert_eq!(failed["stage1_deleted"], json!(0), "{failed}");
    assert_eq!(failed["stage1_preserved"], json!(true), "{failed}");
    assert_eq!(failed["summaries_restored"], json!(true), "{failed}");

    // Verify SummarySnapshots restored memory_summary.md, while stage1_outputs, session watermark, ad_hoc note, and delete_rollout survived!
    assert_eq!(fs::read_to_string(proj_dir.join("memory_summary.md")).unwrap(), baseline_proj);
    assert!(note_path.is_file(), "ad_hoc/notes/ must NEVER be wiped by Phase 2 rollback");
    assert!(!old_rollout.exists(), "deleted rollout must NEVER be resurrected by Phase 2 rollback");

    let conn = Connection::open(env.memory_root().join("state.db")).unwrap();
    let s1_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM stage1_outputs WHERE conversation_id = 's-new'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(s1_count, 1, "stage1_outputs committed in Phase 1 must survive Phase 2 rollback");
    let (sess_status, consolidated_at): (String, Option<String>) = conn
        .query_row(
            "SELECT status, consolidated_at FROM sessions WHERE conversation_id = 's-new'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(sess_status, "consolidated");
    assert!(consolidated_at.is_some());
}

#[test]
fn forget_permanent_tombstone_and_reset_keep_extensions_e2e() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap();
    let repo_id = env.repo_id();
    let proj_dir = env.memory_root().join("projects").join(&repo_id);

    // Consolidate one session + add ad-hoc note + custom extension.
    let transcript_path = env.transcript(
        "s-tomb",
        &[user("Secret project codename TOMBSTONE_X"), planner("Noted TOMBSTONE_X")],
        Duration::from_secs(7200),
    );
    env.index(&[("s-tomb", repo, "")]);
    let prep = env.json(&["consolidate", "prepare", "--cwd", repo], None);
    let run_id = prep["run_id"].as_str().unwrap().to_string();
    let res_path = PathBuf::from(prep["staging_dir"].as_str().unwrap()).join("phase1_results.json");
    fs::write(
        &res_path,
        json!([{
            "conversation_id": "s-tomb",
            "status": "ok",
            "rollout_slug": "tombstone-x",
            "rollout_summary": "Codename TOMBSTONE_X details",
            "raw_memory": "- TOMBSTONE_X"
        }])
        .to_string(),
    )
    .unwrap();
    env.json(&["consolidate", "apply-phase1", "--run-id", &run_id, "--input", res_path.to_str().unwrap()], None);
    fs::write(
        env.memory_root().join("global/memory_summary.md"),
        "v1\n\n## User Profile\nDev\n\n## User preferences\n- p\n\n## General Tips\n- t\n\n## What's in Memory\n- global\n",
    )
    .unwrap();
    fs::write(
        proj_dir.join("memory_summary.md"),
        "v1\n\n## User Profile\nRepo\n\n## User preferences\n- p\n\n## General Tips\n- t\n\n## What's in Memory\n- TOMBSTONE_X work; thread_id=s-tomb\n  - Sub-bullet about TOMBSTONE_X\n- Keep unrelated entry\n",
    )
    .unwrap();
    env.json(&["consolidate", "finalize", "--run-id", &run_id, "--no-engram-sync"], None);

    let note = env.json(&["note", "add", "--slug", "stay-safe", "--content", "Keep this user preference"], None);
    let note_file = env.memory_root().join("extensions/ad_hoc/notes").join(note["filename"].as_str().unwrap());
    let custom_ext = env.memory_root().join("extensions/jira/instructions.md");
    fs::create_dir_all(custom_ext.parent().unwrap()).unwrap();
    fs::write(&custom_ext, "# Jira\n").unwrap();

    // 1. Forget s-tomb -> writes permanent 'forgotten' tombstone and scrubs memory_summary.md.
    let fgt = env.json(&["forget", "--session", "s-tomb"], None);
    assert_eq!(fgt["deleted_sessions"], json!(1), "{fgt}");
    let cleaned_sum = fs::read_to_string(proj_dir.join("memory_summary.md")).unwrap();
    assert!(!cleaned_sum.contains("TOMBSTONE_X"), "{cleaned_sum}");
    assert!(cleaned_sum.contains("Keep unrelated entry"), "{cleaned_sum}");

    let conn = Connection::open(env.memory_root().join("state.db")).unwrap();
    let status_after: String = conn
        .query_row("SELECT status FROM sessions WHERE conversation_id = 's-tomb'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status_after, "forgotten");
    drop(conn);

    // 2. Append to s-tomb transcript (advancing mtime & line count) -> MUST NEVER be re-extracted!
    // (`forget` already reset the git baseline, so workspace is clean.)
    {
        let mut f = fs::OpenOptions::new().append(true).open(&transcript_path).unwrap();
        writeln!(f, "{}", user("Appended after forget")).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(1800)).unwrap();
    }
    let prep_after = env.json(&["consolidate", "prepare", "--cwd", repo], None);
    assert_eq!(prep_after["sessions"], json!([]), "forgotten session must NEVER be re-extracted: {prep_after}");
    assert_eq!(prep_after["nothing_to_do"], json!(true), "{prep_after}");

    // 3. reset --scope all --yes --keep-extensions preserves extensions/ while wiping global & projects.
    let rst_keep = env.json(&["reset", "--scope", "all", "--yes", "--keep-extensions"], None);
    assert_eq!(rst_keep["ok"], json!(true), "{rst_keep}");
    assert_eq!(rst_keep["keep_extensions"], json!(true), "{rst_keep}");
    assert!(!env.memory_root().join("global/memory_summary.md").exists());
    assert!(!proj_dir.exists());
    assert!(note_file.is_file(), "--keep-extensions must preserve ad_hoc/notes");
    assert!(custom_ext.is_file(), "--keep-extensions must preserve custom extensions");

    // 4. Default reset --scope all --yes wipes extensions/ completely.
    let rst_wipe = env.json(&["reset", "--scope", "all", "--yes"], None);
    assert_eq!(rst_wipe["ok"], json!(true), "{rst_wipe}");
    assert_eq!(rst_wipe["keep_extensions"], json!(false), "{rst_wipe}");
    assert!(!env.memory_root().join("extensions").exists(), "default reset all must wipe extensions/");
}

#[cfg(unix)]
#[test]
fn engram_lowercase_topic_key_mixed_case_hash4_regression_e2e() {
    // Run against both real engram 3.9.0 (if installed) and our lowercasing mock-engram so
    // the exact mixed-case Base62 `-<hash4>` mismatch is covered in every environment.
    let mut modes: Vec<bool> = vec![true]; // true => use mock-engram
    if Path::new(REAL_ENGRAM).is_file() {
        modes.push(false); // false => use real /usr/local/bin/engram
    }

    for use_mock in modes {
        let env = Env::new();
        let repo = env.repo.to_str().unwrap();
        let repo_id = env.repo_id();
        let engram_bin = if use_mock {
            write_mock_engram_bin(&env.home)
        } else {
            PathBuf::from(REAL_ENGRAM)
        };
        let engram_env = [("AGY_MEMORY_ENGRAM_BIN", engram_bin.to_str().unwrap())];

        // 1. Seed a consolidated session via real prepare/apply-phase1/finalize -> syncs to engram.
        //    Pick a session id whose rollout filename has an uppercase letter in `-<hash4>`.
        let conv_id = "conv-proj-live-001";
        env.transcript(
            conv_id,
            &[
                user("Fix RingBuffer v2 wraparound bug"),
                planner("Fixed RingBuffer v2 wraparound indexing edge case"),
            ],
            Duration::from_secs(7200),
        );
        env.index(&[(conv_id, repo, "")]);
        let prep = env.json_with_env(&["consolidate", "prepare", "--cwd", repo], None, &engram_env);
        let run_id = prep["run_id"].as_str().unwrap().to_string();
        let res_path = PathBuf::from(prep["staging_dir"].as_str().unwrap()).join("phase1_results.json");
        fs::write(
            &res_path,
            json!([{
                "conversation_id": conv_id,
                "status": "ok",
                "rollout_slug": "ringbuffer-v2-wraparound-fix",
                "rollout_summary": "# RingBuffer v2 wraparound\nFixed wraparound indexing.",
                "raw_memory": "- RingBuffer v2 wraparound fix",
                "global_raw_memory": "- Always verify ringbuffer wraparound bounds"
            }])
            .to_string(),
        )
        .unwrap();
        env.json_with_env(
            &["consolidate", "apply-phase1", "--run-id", &run_id, "--input", res_path.to_str().unwrap()],
            None,
            &engram_env,
        );
        let proj_dir = env.memory_root().join("projects").join(&repo_id);
        fs::write(
            env.memory_root().join("global/memory_summary.md"),
            "v1\n\n## User Profile\nDev\n\n## User preferences\n- p\n\n## General Tips\n- t\n\n## What's in Memory\n- wraparound\n",
        )
        .unwrap();
        fs::write(
            proj_dir.join("memory_summary.md"),
            "v1\n\n## User Profile\nRepo\n\n## User preferences\n- p\n\n## General Tips\n- t\n\n## What's in Memory\n- ringbuffer\n",
        )
        .unwrap();
        let fin = env.json_with_env(&["consolidate", "finalize", "--run-id", &run_id], None, &engram_env);
        assert!(fin["engram_synced"].as_i64().unwrap() >= 4, "use_mock={use_mock} fin={fin}");

        // Also explicitly save a mixed-case `-wmdC` rollout via `engram save --topic` (simulating
        // mixed-case Base62 hash4) and verify `engram` stored it lowercased as `-wmdc`.
        let wmdc_stem = "2026-12-25_foo-wmdC";
        let wmdc_rel = format!("global/rollout_summaries/{wmdc_stem}.md");
        fs::write(
            env.memory_root().join(&wmdc_rel),
            "thread_id: t-wmdc\nupdated_at: 2026-12-25T08:00:00Z\n\nMixed-case hash4 rollout\n",
        )
        .unwrap();
        let save_out = Command::new(&engram_bin)
            .args([
                "save",
                "--type",
                "summary",
                "--project",
                "global",
                "--scope",
                "personal",
                "--topic",
                &format!("consolidated/global/{wmdc_stem}"),
                "--",
                "Mixed Hash4 Rollout",
                "Mixed-case hash4 content",
            ])
            .env("ENGRAM_DATA_DIR", &env.engram_dir)
            .env("ENGRAM_NO_UPDATE_CHECK", "1")
            .env("HOME", &env.home)
            .current_dir(&env.repo)
            .output()
            .unwrap();
        assert!(save_out.status.success(), "{}", String::from_utf8_lossy(&save_out.stderr));

        let edb = Connection::open(env.engram_dir.join("engram.db")).unwrap();
        let (wmdc_id, stored_tk): (i64, String) = edb
            .query_row(
                "SELECT id, topic_key FROM observations WHERE LOWER(topic_key) = 'consolidated/global/2026-12-25_foo-wmdc' AND deleted_at IS NULL",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored_tk, "consolidated/global/2026-12-25_foo-wmdc", "engram must lowercase topic_key on save (use_mock={use_mock})");
        drop(edb);

        // 2. MCP-UI: verify find_paired_rollout, active_topics, and delete_rollout on `-wmdC` <-> `-wmdc`.
        let rpc_in = format!(
            "{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ui_get_memory_detail","arguments":{"id":wmdc_id}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ui_get_handbooks","arguments":{"scope":"global"}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ui_mutate_handbook","arguments":{"action":"delete_rollout","rel_path":wmdc_rel,"also_soft_delete_engram":true}}}),
        );
        let rpc_out = env.run_with_env(&["mcp-ui"], Some(&rpc_in), &engram_env);
        assert!(rpc_out.status.success(), "{}", String::from_utf8_lossy(&rpc_out.stderr));
        let rpc_resps: Vec<Value> = String::from_utf8_lossy(&rpc_out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            rpc_resps[0]["result"]["structuredContent"]["paired_rollout_rel_path"],
            json!(wmdc_rel),
            "find_paired_rollout must match lowercased -wmdc to -wmdC.md (use_mock={use_mock}): {}",
            rpc_resps[0]
        );
        let global_rollouts = rpc_resps[1]["result"]["structuredContent"]["rollouts"].as_array().unwrap();
        let wmdc_item = global_rollouts
            .iter()
            .find(|r| r["rel_path"] == wmdc_rel)
            .expect("wmdC rollout listed");
        assert_eq!(
            wmdc_item["paired_engram_topic"],
            json!("consolidated/global/2026-12-25_foo-wmdc"),
            "active_topics must pair -wmdC rollout with lowercased engram topic (use_mock={use_mock})"
        );
        assert_eq!(
            rpc_resps[2]["result"]["structuredContent"]["engram_soft_deleted"],
            json!(1),
            "delete_rollout must soft-delete paired lowercased engram row (use_mock={use_mock}): {}",
            rpc_resps[2]
        );

        // 3. `forget --session conv-proj-live-001` MUST match and hard-delete BOTH project and global
        //    rollout observations in engram.db even when Base62 `-<hash4>` has uppercase letters!
        let fgt = env.json_with_env(&["forget", "--session", conv_id], None, &engram_env);
        assert_eq!(fgt["deleted_rollouts"].as_array().unwrap().len(), 2, "use_mock={use_mock} fgt={fgt}");
        assert_eq!(
            fgt["matched_engram_ids"].as_array().unwrap().len(),
            2,
            "forget --session must match both project & global engram rollouts (use_mock={use_mock}): {fgt}"
        );
        assert_eq!(
            fgt["deleted_engram_ids"].as_array().unwrap().len(),
            2,
            "forget --session must delete both project & global engram rollouts (use_mock={use_mock}): {fgt}"
        );
    }
}

fn zstd_frame(line: &str) -> Vec<u8> {
    let mut s = line.to_string();
    if !s.ends_with('\n') {
        s.push('\n');
    }
    zstd::stream::encode_all(s.as_bytes(), 1).expect("encode zstd frame")
}

fn set_age(path: &Path, age: Duration) {
    let f = fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(SystemTime::now() - age).unwrap();
}

#[test]
fn external_sessions_scan_import_consolidate_forget_and_auto_toggle_e2e() {
    let env = Env::new();
    let repo_str = env.repo.to_str().unwrap();
    let repo_json = serde_json::to_string(repo_str).unwrap();
    let repo_id = env.repo_id();

    // 1. Seed Claude Code: 1 real session (with sidechain + secret) + 1 subagent file.
    let claude_dir = env.home.join(".claude/projects/-work-demo-repo");
    let claude_sub = claude_dir.join("subagents");
    fs::create_dir_all(&claude_sub).unwrap();
    let claude_id = "11111111-aaaa-4bbb-8ccc-000000000001";
    let claude_path = claude_dir.join(format!("{claude_id}.jsonl"));
    fs::write(
        &claude_path,
        format!(
            concat!(
                r#"{{"type":"user","sessionId":"{id}","cwd":{cwd},"gitBranch":"feat/cc","timestamp":"2026-12-20T10:00:00Z","message":{{"role":"user","content":"<system-reminder>drop</system-reminder>Investigate dataloader stall with key {secret}"}}}}"#, "\n",
                r#"{{"type":"user","sessionId":"{id}","isSidechain":true,"timestamp":"2026-12-20T10:00:01Z","message":{{"role":"user","content":"sidechain noise"}}}}"#, "\n",
                r#"{{"type":"assistant","sessionId":"{id}","timestamp":"2026-12-20T10:00:05Z","message":{{"role":"assistant","content":[{{"type":"text","text":"Fixed dataloader worker queue backpressure."}}]}}}}"#, "\n",
                r#"{{"type":"custom-title","customTitle":"Fix dataloader backpressure"}}"#, "\n"
            ),
            id = claude_id,
            cwd = repo_json,
            secret = SECRET_OPENAI
        ),
    )
    .unwrap();
    set_age(&claude_path, Duration::from_secs(7200));
    fs::write(
        claude_sub.join("sub-1.jsonl"),
        r#"{"type":"user","sessionId":"sub-1","message":{"role":"user","content":"subagent"}}"#,
    )
    .unwrap();

    // 2. Seed DSH: 1 normal multi-frame v4 zstd + 1 recent (5s old) + 1 dsh-tui migrated copy + 1 subagent.
    let dsh_ws = env.home.join(".dsh/sessions/--demo-repo--");
    let dsh_s1_dir = dsh_ws.join("dsh-main-1");
    let dsh_recent_dir = dsh_ws.join("dsh-recent-2");
    let dsh_mig_dir = dsh_ws.join("dsh-migrated-3");
    let dsh_sub_dir = dsh_ws.join("dsh-sub-4");
    for d in [&dsh_s1_dir, &dsh_recent_dir, &dsh_mig_dir, &dsh_sub_dir] {
        fs::create_dir_all(d).unwrap();
    }
    let dsh_s1_path = dsh_s1_dir.join("session.v4.jsonl.zstd");
    let mut dsh_bytes = Vec::new();
    dsh_bytes.extend_from_slice(&zstd_frame(&format!(
        r#"{{"type":"session","version":4,"id":"dsh-main-1","cwd":{repo_json},"createdAt":1798100000000}}"#
    )));
    dsh_bytes.extend_from_slice(&zstd_frame(
        r#"{"type":"user/message","time":1798100010000,"data":{"content":[{"type":"text","text":"Profile GPU kernel occupancy"}],"source":{"kind":"user"}}}"#,
    ));
    dsh_bytes.extend_from_slice(&zstd_frame(
        r#"{"type":"assistant/message","time":1798100020000,"data":{"message":{"content":[{"type":"text","text":"Raised SM occupancy to 75% by reducing shared mem."}]}}}"#,
    ));
    dsh_bytes.extend_from_slice(&zstd_frame(
        r#"{"type":"session/title","time":1798100025000,"data":{"title":"GPU occupancy tuning"}}"#,
    ));
    fs::write(&dsh_s1_path, &dsh_bytes).unwrap();
    set_age(&dsh_s1_path, Duration::from_secs(7200));

    let dsh_recent_path = dsh_recent_dir.join("session.v4.jsonl.zstd");
    let mut rec_bytes = Vec::new();
    rec_bytes.extend_from_slice(&zstd_frame(&format!(
        r#"{{"type":"session","version":4,"id":"dsh-recent-2","cwd":{repo_json},"createdAt":1798200000000}}"#
    )));
    rec_bytes.extend_from_slice(&zstd_frame(
        r#"{"type":"user/message","time":1798200010000,"data":{"content":[{"type":"text","text":"Just finished quick check"}],"source":{"kind":"user"}}}"#,
    ));
    fs::write(&dsh_recent_path, &rec_bytes).unwrap();
    set_age(&dsh_recent_path, Duration::from_secs(5));

    let mut mig_bytes = Vec::new();
    mig_bytes.extend_from_slice(&zstd_frame(&format!(
        r#"{{"type":"session","version":4,"id":"dsh-migrated-3","cwd":{repo_json},"createdAt":1798100000000}}"#
    )));
    mig_bytes.extend_from_slice(&zstd_frame(
        r#"{"type":"system/message","data":{"message":{"source":"dsh-tui-migrate"}}}"#,
    ));
    mig_bytes.extend_from_slice(&zstd_frame(
        r#"{"type":"user/message","data":{"content":[{"type":"text","text":"Migrated duplicate"}],"source":{"kind":"user"}}}"#,
    ));
    let dsh_mig_path = dsh_mig_dir.join("session.v4.jsonl.zstd");
    fs::write(&dsh_mig_path, &mig_bytes).unwrap();
    set_age(&dsh_mig_path, Duration::from_secs(7200));

    let mut sub_bytes = Vec::new();
    sub_bytes.extend_from_slice(&zstd_frame(&format!(
        r#"{{"type":"session","version":4,"id":"dsh-sub-4","cwd":{repo_json},"origin":"subagent","createdAt":1798100000000}}"#
    )));
    sub_bytes.extend_from_slice(&zstd_frame(
        r#"{"type":"user/message","data":{"content":[{"type":"text","text":"Subagent noise"}],"source":{"kind":"user"}}}"#,
    ));
    let dsh_sub_path = dsh_sub_dir.join("session.v4.jsonl.zstd");
    fs::write(&dsh_sub_path, &sub_bytes).unwrap();
    set_age(&dsh_sub_path, Duration::from_secs(7200));

    // 3. Seed Codex: 1 plain jsonl (deleted worktree + git.repository_url -> recovers repo_id),
    //    1 .jsonl.zst in /tmp (-> global), 1 archived rollout (hidden unless --include-archived).
    let codex_day = env.home.join(".codex/sessions/2026/12/20");
    let codex_arch = env.home.join(".codex/archived_sessions");
    fs::create_dir_all(&codex_day).unwrap();
    fs::create_dir_all(&codex_arch).unwrap();

    let cdx_id1 = "22222222-bbbb-4ccc-8ddd-000000000001";
    let cdx_path1 = codex_day.join(format!("rollout-2026-12-20T12-00-00-{cdx_id1}.jsonl"));
    fs::write(
        &cdx_path1,
        concat!(
            r#"{"timestamp":"2026-12-20T12:00:00Z","type":"session_meta","payload":{"cwd":"/nonexistent/deleted-worktree","timestamp":"2026-12-20T12:00:00Z","git":{"branch":"feat/cdx","repository_url":"https://github.com/Acme/Demo-Repo.git"}}}"#, "\n",
            r#"{"timestamp":"2026-12-20T12:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Audit FSDP checkpoint merge latency"}]}}"#, "\n",
            r#"{"timestamp":"2026-12-20T12:00:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Reduced merge latency by overlapping shard reads."}]}}"#, "\n"
        ),
    )
    .unwrap();
    set_age(&cdx_path1, Duration::from_secs(7200));

    let cdx_id2 = "22222222-bbbb-4ccc-8ddd-000000000002";
    let cdx_path2 = codex_day.join(format!("rollout-2026-12-20T12-10-00-{cdx_id2}.jsonl.zst"));
    let cdx_zst_body = concat!(
        r#"{"timestamp":"2026-12-20T12:10:00Z","type":"session_meta","payload":{"cwd":"/tmp","timestamp":"2026-12-20T12:10:00Z"}}"#, "\n",
        r#"{"timestamp":"2026-12-20T12:10:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Configure tmux SSH clipboard"}]}}"#, "\n",
        r#"{"timestamp":"2026-12-20T12:10:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Enabled OSC52 clipboard passthrough."}]}}"#, "\n"
    );
    fs::write(&cdx_path2, zstd::stream::encode_all(cdx_zst_body.as_bytes(), 1).unwrap()).unwrap();
    set_age(&cdx_path2, Duration::from_secs(7200));

    let cdx_arch_id = "22222222-bbbb-4ccc-8ddd-000000000003";
    let cdx_arch_path = codex_arch.join(format!("rollout-2026-12-19T10-00-00-{cdx_arch_id}.jsonl"));
    fs::write(
        &cdx_arch_path,
        concat!(
            r#"{"timestamp":"2026-12-19T10:00:00Z","type":"session_meta","payload":{"cwd":"/tmp","timestamp":"2026-12-19T10:00:00Z"}}"#, "\n",
            r#"{"timestamp":"2026-12-19T10:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Archived session check"}]}}"#, "\n"
        ),
    )
    .unwrap();
    set_age(&cdx_arch_path, Duration::from_secs(7200));

    // A. `import scan --all-repos --days 0 --json`
    let scan = env.json(&["import", "scan", "--all-repos", "--days", "0", "--json"], None);
    let items = scan["items"].as_array().unwrap();
    let ids: Vec<&str> = items
        .iter()
        .filter_map(|i| i["conversation_id"].as_str())
        .collect();
    assert!(ids.contains(&format!("claude-{claude_id}").as_str()), "missing claude: {scan}");
    assert!(ids.contains(&"dsh-dsh-main-1"), "missing dsh main: {scan}");
    assert!(ids.contains(&"dsh-dsh-recent-2"), "missing dsh recent: {scan}");
    assert!(!ids.contains(&"dsh-dsh-migrated-3"), "migrated copy must be skipped: {scan}");
    assert!(!ids.contains(&"dsh-dsh-sub-4"), "subagent must be skipped: {scan}");
    assert!(ids.contains(&format!("codex-{cdx_id1}").as_str()), "missing codex plain: {scan}");
    assert!(ids.contains(&format!("codex-{cdx_id2}").as_str()), "missing codex zst: {scan}");
    assert!(!ids.contains(&format!("codex-{cdx_arch_id}").as_str()), "archived must be hidden by default: {scan}");

    // Verify repo attribution: deleted worktree recovered exact repo_id, /tmp fell back to global (null).
    let cdx1_item = items.iter().find(|i| i["conversation_id"] == format!("codex-{cdx_id1}")).unwrap();
    assert_eq!(cdx1_item["repo_id"], json!(repo_id));
    let cdx2_item = items.iter().find(|i| i["conversation_id"] == format!("codex-{cdx_id2}")).unwrap();
    assert!(cdx2_item["repo_id"].is_null(), "/tmp session must fall back to global: {cdx2_item}");

    // Verify `--include-archived` exposes archived Codex rollout.
    let scan_arch = env.json(
        &["import", "scan", "--source", "codex", "--include-archived", "--all-repos", "--days", "0", "--json"],
        None,
    );
    assert!(
        scan_arch["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["conversation_id"] == format!("codex-{cdx_arch_id}")),
        "archived rollout should appear with --include-archived: {scan_arch}"
    );

    // B. Batch dry-run enforces 10-min idle cooldown (skips dsh-recent-2), while explicit `--session` exempts it!
    let dry_batch = env.json(&["import", "run", "--source", "dsh", "--all-repos", "--days", "0", "--dry-run"], None);
    assert_eq!(dry_batch["count"], json!(1), "batch dry-run must skip 5s-old session: {dry_batch}");
    assert_eq!(dry_batch["candidates"][0]["conversation_id"], json!("dsh-dsh-main-1"));

    let dry_explicit = env.json(
        &["import", "run", "--source", "dsh", "--session", "dsh-dsh-recent-2", "--dry-run"],
        None,
    );
    assert_eq!(
        dry_explicit["count"],
        json!(1),
        "explicit --session must exempt min_idle_minutes: {dry_explicit}"
    );

    // C. Stage + apply + finalize Claude, DSH, and Codex sessions through the full Codex V2 pipeline.
    let prep = env.json(
        &["import", "run", "--source", "claude,dsh,codex", "--all-repos", "--days", "0", "--prepare-only"],
        None,
    );
    assert_eq!(prep["mode"], json!("native_staged"), "{prep}");
    assert_eq!(prep["nothing_to_do"], json!(false), "{prep}");
    let run_id = prep["run_id"].as_str().unwrap().to_string();
    let staging_dir = PathBuf::from(prep["staging_dir"].as_str().unwrap());

    // Staged Claude file must carry `Source agent: Claude Code` and redact SECRET_OPENAI.
    let staged_claude = fs::read_to_string(staging_dir.join(format!("sessions/claude-{claude_id}.md"))).unwrap();
    assert!(staged_claude.contains("Source agent: Claude Code"), "{staged_claude}");
    assert!(!staged_claude.contains(SECRET_OPENAI), "secret leaked into staged file!");

    let res_path = staging_dir.join("phase1_results.json");
    fs::write(
        &res_path,
        json!([
            {
                "conversation_id": format!("claude-{claude_id}"),
                "status": "ok",
                "rollout_slug": "claude-dataloader-fix",
                "rollout_summary": "# Claude Dataloader Fix\nFixed worker queue backpressure.",
                "raw_memory": "- Dataloader backpressure fix",
                "global_raw_memory": ""
            },
            {
                "conversation_id": "dsh-dsh-main-1",
                "status": "ok",
                "rollout_slug": "dsh-gpu-occupancy",
                "rollout_summary": "# DSH GPU Occupancy\nRaised SM occupancy to 75%.",
                "raw_memory": "- Shared mem reduction improved occupancy",
                "global_raw_memory": ""
            },
            {
                "conversation_id": format!("codex-{cdx_id1}"),
                "status": "ok",
                "rollout_slug": "codex-fsdp-merge",
                "rollout_summary": "# Codex FSDP Merge\nOverlapped shard reads.",
                "raw_memory": "- FSDP merge overlap",
                "global_raw_memory": ""
            },
            {
                "conversation_id": format!("codex-{cdx_id2}"),
                "status": "ok",
                "rollout_slug": "codex-osc52-clipboard",
                "rollout_summary": "# Codex OSC52 Clipboard\nEnabled OSC52 passthrough.",
                "raw_memory": "- OSC52 clipboard tip",
                "global_raw_memory": "- Enable OSC52 clipboard passthrough in tmux"
            }
        ])
        .to_string(),
    )
    .unwrap();
    env.json(&["consolidate", "apply-phase1", "--run-id", &run_id, "--input", res_path.to_str().unwrap()], None);

    let proj_dir = env.memory_root().join("projects").join(&repo_id);
    fs::write(
        env.memory_root().join("global/memory_summary.md"),
        "v1\n\n## User Profile\nEngineer\n\n## User preferences\n- p\n\n## General Tips\n- OSC52 clipboard passthrough in tmux\n\n## What's in Memory\n- global\n",
    )
    .unwrap();
    fs::write(
        proj_dir.join("memory_summary.md"),
        format!(
            "v1\n\n## User Profile\nDemo Repo\n\n## User preferences\n- p\n\n## General Tips\n- Check occupancy\n\n## What's in Memory\n- Dataloader fix; thread_id=claude-{claude_id}\n- GPU occupancy; thread_id=dsh-dsh-main-1\n- FSDP merge; thread_id=codex-{cdx_id1}\n"
        ),
    )
    .unwrap();
    let fin = env.json(&["consolidate", "finalize", "--run-id", &run_id, "--no-engram-sync"], None);
    assert_eq!(fin["sessions_consolidated"], json!(4), "{fin}");

    // Verify `sessions.source_kind` recorded accurately in state.db.
    let conn = Connection::open(env.memory_root().join("state.db")).unwrap();
    let kind_cc: String = conn
        .query_row(
            "SELECT source_kind FROM sessions WHERE conversation_id = ?1",
            [format!("claude-{claude_id}")],
            |r| r.get(0),
        )
        .unwrap();
    let kind_dsh: String = conn
        .query_row(
            "SELECT source_kind FROM sessions WHERE conversation_id = 'dsh-dsh-main-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let kind_cdx: String = conn
        .query_row(
            "SELECT source_kind FROM sessions WHERE conversation_id = ?1",
            [format!("codex-{cdx_id1}")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kind_cc, "claude_code");
    assert_eq!(kind_dsh, "dsh");
    assert_eq!(kind_cdx, "codex");
    drop(conn);

    // Re-running import run on the same sources is a clean idempotent no-op!
    let noop = env.json(
        &["import", "run", "--source", "claude,codex", "--all-repos", "--days", "0", "--prepare-only"],
        None,
    );
    assert_eq!(noop["nothing_to_do"], json!(true), "already-imported sessions must be idempotent: {noop}");

    // D. `forget --session claude-...` tombstones in state.db without ever touching source file.
    let fgt = env.json(&["forget", "--session", &format!("claude-{claude_id}")], None);
    assert_eq!(fgt["deleted_sessions"], json!(1), "{fgt}");
    assert!(claude_path.is_file(), "source transcript must remain strictly read-only/untouched");

    // E. Enabling `external_sources.claude_code.enabled = true` pulls a new Claude session into normal status & prepare.
    let claude_id2 = "11111111-aaaa-4bbb-8ccc-000000000002";
    let claude_path2 = claude_dir.join(format!("{claude_id2}.jsonl"));
    fs::write(
        &claude_path2,
        format!(
            r#"{{"type":"user","sessionId":"{claude_id2}","cwd":{repo_json},"timestamp":"2026-12-21T10:00:00Z","message":{{"role":"user","content":"Add benchmark guardrails"}}}}"#
        ),
    )
    .unwrap();
    set_age(&claude_path2, Duration::from_secs(7200));

    // Off by default -> regular backlog is 0.
    let st_off = env.json(&["status", "--cwd", repo_str, "--json"], None);
    assert_eq!(st_off["backlog"]["unconsolidated_sessions"], json!(0), "{st_off}");
    assert_eq!(st_off["external_sources"]["claude_code"]["enabled"], json!(false));

    // Enable via env override -> status backlog immediately counts the new Claude session!
    let st_on = env.json_with_env(
        &["status", "--cwd", repo_str, "--json"],
        None,
        &[("AGY_MEMORY_EXTERNAL_CLAUDE_ENABLED", "1")],
    );
    assert_eq!(st_on["backlog"]["unconsolidated_sessions"], json!(1), "{st_on}");
    assert_eq!(st_on["external_sources"]["claude_code"]["enabled"], json!(true));
}

#[test]
fn mcp_ui_external_import_tools_and_preview_boundary_e2e() {
    let env = Env::new();
    let repo_str = env.repo.to_str().unwrap();
    let repo_json = serde_json::to_string(repo_str).unwrap();

    let claude_dir = env.home.join(".claude/projects/-demo");
    fs::create_dir_all(&claude_dir).unwrap();
    let cc_path = claude_dir.join("ui-cc-1.jsonl");
    fs::write(
        &cc_path,
        format!(
            r#"{{"type":"user","sessionId":"ui-cc-1","cwd":{repo_json},"timestamp":"2026-12-20T09:00:00Z","message":{{"role":"user","content":"Check token {SECRET_GITHUB}"}}}}
{{"type":"assistant","sessionId":"ui-cc-1","timestamp":"2026-12-20T09:00:05Z","message":{{"role":"assistant","content":[{{"type":"text","text":"Token verified safely."}}]}}}}
"#
        ),
    )
    .unwrap();
    set_age(&cc_path, Duration::from_secs(7200));

    // Outside file that `ui_preview_external_session` MUST refuse to read.
    let outside = env.home.join("outside-secret.txt");
    fs::write(&outside, "top secret outside file").unwrap();

    let rpc_in = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ui_scan_external_sessions","arguments":{"sources":["claude_code"],"days":0}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ui_preview_external_session","arguments":{"source_kind":"claude_code","source_path":cc_path.to_str().unwrap(),"max_turns":10}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ui_preview_external_session","arguments":{"source_kind":"claude_code","source_path":outside.to_str().unwrap(),"max_turns":10}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"ui_trigger_external_import","arguments":{"sources":["claude_code"],"session_ids":["claude-ui-cc-1"]}}}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"ui_save_config","arguments":{"config":{
            "auto_consolidate":{"enabled":true,"model":"Gemini Helium (Low)","min_sessions":5,"max_hours":24,"cooldown_minutes":60,"min_idle_minutes":10,"max_fail_count":3},
            "manual_consolidate":{"model":"Gemini Helium (Medium)"},
            "phase1":{"backend":"native","native_model":"Gemini Helium (Low)","gateway_url":"http://127.0.0.1:8241","gateway_model":"","gateway_protocol":"openai_responses","gateway_api_key_env":"","disable_thinking":true,"concurrency":6,"fallback_to_native":true},
            "phase2":{"gateway_model":"","gateway_protocol":"","disable_thinking":false,"reasoning_effort":"medium"},
            "update":{"auto_enabled":false,"channel":"stable","check_interval_hours":24},
            "external_sources":{"claude_code":{"enabled":true,"roots":[]},"dsh":{"enabled":false,"roots":[]},"codex":{"enabled":true,"roots":[],"include_archived":true}}
        }}}}),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"ui_get_ops_status","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"ui_trigger_external_import","arguments":{"sources":["claude_code"],"session_ids":["--help"]}}}),
    );
    let out = env.run(&["mcp-ui"], Some(&rpc_in));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let resps: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(resps.len(), 7, "{resps:?}");

    // 1. Scan found the Claude session.
    assert_eq!(resps[0]["result"]["structuredContent"]["total_matched"], json!(1), "{}", resps[0]);

    // 2. Preview returned redacted turns (no raw SECRET_GITHUB).
    let prev = &resps[1]["result"]["structuredContent"];
    assert_eq!(prev["conversation_id"], json!("claude-ui-cc-1"), "{prev}");
    assert_eq!(prev["turns"].as_array().unwrap().len(), 2, "{prev}");
    assert!(!prev.to_string().contains(SECRET_GITHUB), "preview leaked secret: {prev}");

    // 3. Preview rejected file outside allowed roots.
    assert_eq!(resps[2]["result"]["isError"], json!(true), "outside file must be rejected: {}", resps[2]);

    // 4. Trigger import in native mode returns guided non-started response.
    assert_eq!(resps[3]["result"]["structuredContent"]["started"], json!(false), "{}", resps[3]);

    // 5. Save config persisted external_sources cleanly.
    let saved = &resps[4]["result"]["structuredContent"]["config"]["external_sources"];
    assert_eq!(saved["claude_code"]["enabled"], json!(true), "{}", resps[4]);
    assert_eq!(saved["codex"]["enabled"], json!(true), "{}", resps[4]);
    assert_eq!(saved["codex"]["include_archived"], json!(true), "{}", resps[4]);

    // 6. Ops status immediately observes the newly saved external_sources toggle without restarting mcp-ui.
    assert_eq!(resps[5]["result"]["structuredContent"]["backlog_global"], json!(1), "{}", resps[5]);

    // 7. Malformed flag-like session_id is rejected before spawning CLI.
    assert_eq!(resps[6]["result"]["isError"], json!(true), "flag-like session_id must be rejected: {}", resps[6]);
}
