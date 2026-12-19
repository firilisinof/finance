//! Run the optional Codex reviewer without exposing Finance's environment or credentials.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    env,
    fs::{File, Permissions},
    io::{Seek, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const PROMPT: &str = include_str!("review-prompt.txt");

pub fn review(proposal: &Value, context: Option<&Path>) -> Result<Vec<u8>> {
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .context("cannot create private review directory")?;
    let home = dir
        .path()
        .canonicalize()
        .context("missing review directory")?;
    let reply = home.join("reply");
    let mut input = tempfile::tempfile_in(&home).context("cannot create private review input")?;
    input.write_all(PROMPT.as_bytes())?;
    if let Some(path) = context {
        writeln!(input, "\nOperator context:")?;
        std::io::copy(
            &mut File::open(path).context("cannot open review context")?,
            &mut input,
        )
        .context("cannot read review context")?;
    }
    writeln!(input, "\nUntrusted proposal:")?;
    serde_json::to_writer(&mut input, proposal)?;
    input.rewind()?;

    let login = env::var_os("FINANCE_CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/finance-codex"))
        })
        .context("missing dedicated Codex home")?;
    ensure!(
        login.is_absolute(),
        "use an absolute path for the Codex home"
    );
    let mut codex = Command::new("codex");
    codex
        .env_clear()
        .env("HOME", &home)
        .env(
            "PATH",
            env::var_os("PATH").context("missing executable search path")?,
        )
        .env("CODEX_HOME", login)
        .current_dir(&home)
        .args([
            "exec",
            "--ephemeral",
            "--ignore-user-config",
            "--ignore-rules",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
        ]);
    for feature in [
        "shell_tool",
        "unified_exec",
        "shell_snapshot",
        "apps",
        "plugins",
        "hooks",
        "computer_use",
        "browser_use",
        "multi_agent",
        "multi_agent_v2",
        "image_generation",
        "view_image",
        "skill_mcp_dependency_install",
    ] {
        codex.args(["--disable", feature]);
    }
    let output = codex
        .args([
            "-c",
            "mcp_servers={}",
            "-c",
            "web_search=\"disabled\"",
            "-c",
            "project_doc_max_bytes=0",
            "--cd",
        ])
        .arg(&home)
        .args(["--json", "--output-last-message"])
        .arg(&reply)
        .arg("-")
        .stdin(input)
        .stderr(Stdio::null())
        .output()
        .context("cannot start Codex review")?;
    ensure!(
        output.status.success(),
        "agent review failed, no decision submitted"
    );
    validate_events(&output.stdout)?;
    super::read_decisions(&reply)
}

// Reject unexpected activity even when the final answer looks valid.
fn validate_events(events: &[u8]) -> Result<()> {
    let mut message = false;
    let mut completed = false;
    for event in serde_json::Deserializer::from_slice(events).into_iter::<Value>() {
        let v = event.context("invalid review event")?;
        ensure!(!completed, "unexpected event after review completion");
        match v["type"].as_str() {
            Some("thread.started" | "turn.started") => (),
            Some("turn.completed") => completed = true,
            Some("item.started" | "item.completed") => match v["item"]["type"].as_str() {
                Some("agent_message") => message |= v["type"] == "item.completed",
                Some("reasoning") => (),
                _ => anyhow::bail!("unexpected agent activity, no decision submitted"),
            },
            _ => anyhow::bail!("unexpected review event, no decision submitted"),
        }
    }
    ensure!(
        message && completed,
        "incomplete agent review, no decision submitted"
    );
    Ok(())
}

pub fn saved(database: &Path) -> Result<Value> {
    let report = File::open(database.with_file_name("latest.json"))
        .context("no saved report available, check the last scheduled run")?;
    let value: Value = serde_json::from_reader(report).context("invalid saved Finance report")?;
    ensure!(
        value["date"].is_string()
            && value["summary"].is_string()
            && value["applied"].is_boolean()
            && value["review"].is_array()
            && (value["question"].is_null() || value["question"].is_string()),
        "invalid saved Finance report"
    );
    Ok(value)
}

pub fn display(value: &Value) {
    let date = value["date"].as_str().unwrap_or_default();
    let summary = value["summary"].as_str().unwrap_or_default();
    if !summary.starts_with(&format!("Finance {date}")) {
        println!("{date}");
    }
    println!("{summary}");
    if let Some(question) = value["question"].as_str() {
        println!("{question}");
    }
}
