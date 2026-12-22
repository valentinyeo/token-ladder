use crate::config::{
    config_beside_exe, iso_stamp, parse_stamp, Config, Credits, LaneSpec, Limits, Pools, StatePaths,
    Status,
};
use crate::domain::{Rung, RungContext, RUNGS};
use crate::picker::{self, PickContext};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const NO_LANE_EXIT: u8 = 75;
pub const FAILED_EXIT: u8 = 1;
pub const USAGE_EXIT: u8 = 2;
pub const DEFAULT_BRIEF: &str = "brief.txt";
pub const AUTHOR_BRIEF_LINE: &str = "Your PR body must contain exactly: Author model: {}";
pub const TIME_BUDGET_PREFIX: &str = "Time budget:";
pub const TIMEOUT_SECONDS_ENV: &str = "PLAN_PICK_TIMEOUT_SECONDS";
pub const DEADLINE_UTC_ENV: &str = "PLAN_PICK_DEADLINE_UTC";
pub const WORKER_MARKER: &str = "PLAN_PICK_WORKER";
pub const AUTHOR_MARKER: &str = "PLAN_PICK_AUTHOR_MODEL";
pub const CALLER_MARKER: &str = "MULTIBOT_SESSION";
pub const REMOVED_PREFIXES: [&str; 3] = ["MULTIPROMPT_", "MULTIBOT_", "HYPERTASK_"];
pub const REMOVED_NAMES: [&str; 2] = ["HT_TOKEN", AUTHOR_MARKER];
pub const ERROR_CHARS: usize = 4000;
pub const SUMMARY_CHARS: usize = 300;

#[derive(Debug, thiserror::Error)]
pub enum RunnerError {
    #[error("{0}")]
    Message(String),
    #[error("cannot read {path}: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot write {path}: {source}")]
    Write {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot parse {path}: {source}")]
    Parse {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("cannot run the worker: {0}")]
    Spawn(#[source] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    Credit,
    Rate,
    Silent,
}

impl LimitKind {
    pub fn why(self) -> &'static str {
        match self {
            LimitKind::Credit => "is out of credit",
            LimitKind::Rate => "hit a rate or usage limit",
            LimitKind::Silent => "exited with no output",
        }
    }

    pub fn source(self) -> &'static str {
        match self {
            LimitKind::Credit => "quota error",
            LimitKind::Rate => "429",
            LimitKind::Silent => "silent exit",
        }
    }

    pub fn hours(self, cfg: &Config) -> f64 {
        match self {
            LimitKind::Credit => cfg.credit_limited_hours,
            LimitKind::Rate | LimitKind::Silent => cfg.limited_hours,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Finished,
    Limited,
    Environment,
    Work,
    Cancelled,
    None,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Finished => "finished",
            Outcome::Limited => "limited",
            Outcome::Environment => "environment",
            Outcome::Work => "work",
            Outcome::Cancelled => "cancelled",
            Outcome::None => "none",
        }
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AttemptRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rung: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<f64>,
}

impl AttemptRecord {
    pub fn climbed_before(&self) -> Option<Rung> {
        let rung = self.rung.as_deref()?.parse::<Rung>().ok()?;
        Some(rung)
    }

    pub fn is_work_failure(&self) -> bool {
        self.failure.as_deref() == Some("work")
    }
}

pub struct RunRequest<'a> {
    pub cfg: &'a Config,
    pub pools: &'a Pools,
    pub credits: &'a Credits,
    pub status: Option<&'a Status>,
    pub paths: &'a StatePaths,
    pub brief: PathBuf,
    pub excluded: Vec<String>,
    pub rung: Option<RungContext>,
    pub pinned: Option<LaneSpec>,
    pub now: f64,
}

#[derive(Debug, Clone)]
pub struct Attempt {
    pub code: i32,
    pub output: String,
    pub seconds: f64,
}

pub fn run(request: &RunRequest<'_>) -> Result<u8, RunnerError> {
    if let Some(home) = std::env::var_os("HOME") {
        prepend_worker_rules(&request.brief, Path::new(&home))?;
    }
    append_time_budget(&request.brief)?;
    let brief_text = std::fs::read_to_string(&request.brief).unwrap_or_default();
    let job = job_key(&brief_text);
    let attempts = read_attempts(&request.paths.rung_attempts())?;
    let rung_ctx = match &request.rung {
        Some(explicit) => explicit.clone(),
        None => resolve_rung(&brief_text, &attempts, &job)?,
    };
    let limits_path = request.paths.limits();
    let launches_path = request.paths.launches();
    let attempts_path = request.paths.rung_attempts();
    let caller = caller_name();
    let started_at = request.now;
    let mut now = started_at;
    let mut tried: Vec<String> = Vec::new();
    loop {
        if !tried.is_empty() {
            now = crate::usage::now_epoch();
        }
        let lanes: Vec<LaneSpec> = request
            .cfg
            .lanes
            .iter()
            .filter(|lane| !tried.iter().any(|name| name == &lane.lane))
            .cloned()
            .collect();
        let cfg = Config {
            lanes,
            ..request.cfg.clone()
        };
        let limits: Limits = read_limits(&limits_path)?;
        let stamp = now.max(0.0) as i64;
        let ctx = PickContext::new(&cfg, request.pools, request.credits, &limits, stamp)
            .excluding(request.excluded.iter().chain(&tried).cloned().collect())
            .pinning(request.pinned.as_ref());
        let ctx = match request.status {
            Some(status) => ctx.with_status(status),
            None => ctx,
        };
        let result = picker::pick(&ctx, &rung_ctx);
        if !result.picked() {
            let row = launch_row(
                now,
                None,
                &rung_ctx,
                &caller,
                Outcome::None,
                None,
                None,
                &result.reason,
            );
            append_launch(&launches_path, &row)?;
            record_no_lane(&attempts_path, &job, now, &rung_ctx)?;
            eprintln!("plan-pick: no lane left, nothing ran. {}", result.reason);
            return Ok(NO_LANE_EXIT);
        }
        let lane_name = result.plan.clone();
        let command = result.command.clone().unwrap_or_default();
        let model = author_model(&command);
        let (command, brief_copy) = lane_brief(&command, &request.brief, model.as_deref());
        if model.is_none() {
            eprintln!(
                "plan-pick: lane {lane_name} gets no Author model line (no readable --model or unknown family)"
            );
        }
        let attempt = run_worker(&command);
        drop_brief(&brief_copy);
        let attempt = attempt?;
        let empty = attempt.output.trim().is_empty();
        let pr_url = last_pr_url(&attempt.output);
        let cancelled = attempt.code == 130;
        if let Some(refused) =
            environment_refusal(&attempt.output).filter(|_| !cancelled && pr_url.is_none())
        {
            let row = launch_row(
                now,
                Some(&lane_name),
                &rung_ctx,
                &caller,
                Outcome::Environment,
                Some(attempt.code),
                None,
                &refused,
            );
            append_launch(&launches_path, &row)?;
            record_attempt(
                &attempts_path,
                &job,
                AttemptRecord {
                    event: Some("finish".to_string()),
                    exit_code: Some(attempt.code),
                    pr_url: None,
                    failure: Some("environment".to_string()),
                    rung: Some(rung_ctx.rung.as_str().to_string()),
                    finished_at: Some(finished_at(started_at, attempt.seconds)),
                },
            )?;
            eprintln!(
                "plan-pick: lane {lane_name} stopped on an environment refusal ({refused}); recorded as environment, no rung climb"
            );
            return Ok(FAILED_EXIT);
        }
        if let Some((kind, error_line)) = detect_limit(attempt.code, &attempt.output, empty) {
            let hours = kind.hours(request.cfg);
            let why = kind.why();
            let reason = format!("lane {lane_name} {why}");
            let until = mark_limited(
                &limits_path,
                &lane_name,
                hours,
                now,
                why,
                kind.source(),
                &error_line,
            )?;
            let row = launch_row(
                now,
                Some(&lane_name),
                &rung_ctx,
                &caller,
                Outcome::Limited,
                Some(attempt.code),
                None,
                why,
            );
            append_launch(&launches_path, &row)?;
            record_attempt(
                &attempts_path,
                &job,
                AttemptRecord {
                    event: Some("finish".to_string()),
                    exit_code: Some(attempt.code),
                    pr_url: None,
                    failure: Some(if kind == LimitKind::Silent {
                        "silent".to_string()
                    } else {
                        "lane".to_string()
                    }),
                    rung: Some(rung_ctx.rung.as_str().to_string()),
                    finished_at: Some(finished_at(started_at, attempt.seconds)),
                },
            )?;
            let next = if request.pinned.is_some() {
                "pinned lane, no fallback"
            } else {
                "trying the next lane"
            };
            eprintln!(
                "plan-pick: {reason} (exit {}); skipped until {}, {next}",
                attempt.code,
                until_text(until, now)
            );
            tried.push(lane_name);
            continue;
        }
        let success = attempt.code == 0;
        let failure = if cancelled {
            Some("cancelled".to_string())
        } else if success && pr_url.is_some() {
            None
        } else {
            Some("work".to_string())
        };
        let row = launch_row(
            now,
            Some(&lane_name),
            &rung_ctx,
            &caller,
            if cancelled {
                Outcome::Cancelled
            } else if success {
                Outcome::Finished
            } else {
                Outcome::Work
            },
            Some(attempt.code),
            pr_url.as_deref(),
            last_words(&attempt.output).as_str(),
        );
        append_launch(&launches_path, &row)?;
        record_attempt(
            &attempts_path,
            &job,
            AttemptRecord {
                event: Some("finish".to_string()),
                exit_code: Some(attempt.code),
                pr_url: pr_url.clone(),
                failure,
                rung: Some(rung_ctx.rung.as_str().to_string()),
                finished_at: Some(finished_at(started_at, attempt.seconds)),
            },
        )?;
        println!(
            "plan-pick: {}",
            attempt_line(&lane_name, &attempt, pr_url.as_deref(), empty)
        );
        if success {
            return Ok(0);
        }
        return Ok(exit_code(attempt.code));
    }
}

fn finished_at(now: f64, seconds: f64) -> f64 {
    now + seconds
}

pub fn exit_code(code: i32) -> u8 {
    if code == 0 {
        0
    } else {
        u8::try_from(code.clamp(1, 255)).unwrap_or(FAILED_EXIT)
    }
}

pub fn limit_kind(code: i32, output: &str, empty: bool) -> Option<LimitKind> {
    detect_limit(code, output, empty).map(|(kind, _)| kind)
}

pub fn detect_limit(code: i32, output: &str, empty: bool) -> Option<(LimitKind, String)> {
    if matches!(code, 124 | 130 | 137 | 143) {
        return None;
    }
    if empty {
        return Some((LimitKind::Silent, String::new()));
    }
    if code == 0 {
        return None;
    }
    let mut start = output.len().saturating_sub(ERROR_CHARS * 4);
    if start > 0 && output.as_bytes()[start - 1] != b'\n' {
        start += output.as_bytes()[start..]
            .iter()
            .position(|byte| *byte == b'\n')?
            + 1;
    }
    for line in output[start..]
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(40)
    {
        let texts = if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(line) {
            if object.get("outcome").and_then(Value::as_str) == Some("interrupted")
                || matches!(
                    object.get("type").and_then(Value::as_str),
                    Some("tool_call" | "tool_result" | "tool_execution_update" | "turn_start")
                )
            {
                continue;
            }
            let mut messages = Vec::new();
            match object.get("type").and_then(Value::as_str) {
                Some("message_start" | "message_end" | "turn_end") => {
                    messages.extend(object.get("message"));
                }
                Some("agent_end") => {
                    if let Some(items) = object.get("messages").and_then(Value::as_array) {
                        messages.extend(items.iter().rev().filter(|message| {
                            message.get("role").and_then(Value::as_str) == Some("assistant")
                        }));
                    }
                }
                _ => {}
            }
            let messages = messages
                .into_iter()
                .filter_map(Value::as_object)
                .filter(|message| {
                    ["stopReason", "stop_reason"]
                        .iter()
                        .any(|field| message.get(*field).and_then(Value::as_str) == Some("error"))
                });
            let mut texts = Vec::new();
            for (object, top_level) in
                std::iter::once((&object, true)).chain(messages.map(|message| (message, false)))
            {
                let mut error_fields = vec!["error", "errorMessage", "error_message"];
                if object.get("type").and_then(Value::as_str) == Some("auto_retry_end")
                    || object.get("success").and_then(Value::as_bool) == Some(false)
                {
                    error_fields.extend(["finalError", "final_error"]);
                }
                let has_error = error_fields.iter().any(|field| {
                    object.get(*field).is_some_and(|value| match value {
                        Value::Null | Value::Bool(false) => false,
                        Value::String(text) => !text.trim().is_empty(),
                        Value::Array(items) => !items.is_empty(),
                        Value::Object(fields) => !fields.is_empty(),
                        _ => true,
                    })
                });
                if !has_error
                    && (!top_level
                        || !["type", "outcome", "stopReason", "stop_reason"]
                            .iter()
                            .any(|field| {
                                object.get(*field).and_then(Value::as_str) == Some("error")
                            }))
                {
                    continue;
                }
                if top_level {
                    error_fields.extend(["message", "detail", "reason"]);
                }
                texts.extend(error_fields.iter().filter_map(|field| {
                    let value = object.get(*field)?;
                    match value {
                        Value::String(text) => Some(text.clone()),
                        _ if *field == "message" => None,
                        _ => Some(value.to_string()),
                    }
                }));
                for error in std::iter::once(object)
                    .chain(object.get("error").and_then(Value::as_object))
                {
                    for field in ["status", "statusCode", "status_code", "code"] {
                        if let Some(status @ (402 | 429)) = error.get(field).and_then(Value::as_u64) {
                            texts.push(format!("status: {status}"));
                        }
                    }
                }
            }
            texts
        } else {
            vec![line.to_string()]
        };
        for error_text in texts {
            let text = error_text.to_ascii_lowercase();
            if credit_text(&text) {
                return Some((LimitKind::Credit, error_text));
            }
            if rate_text(&text) {
                return Some((LimitKind::Rate, error_text));
            }
        }
    }
    None
}

fn credit_text(text: &str) -> bool {
    [
        "http 402",
        "status 402",
        "status: 402",
        "status_code: 402",
        "statuscode: 402",
        "status=402",
        "status_code=402",
        "\"status\": 402",
        "\"code\":402",
        "\"code\": 402",
        "\"status\":\"402\"",
        "\"code\":\"402\"",
        "402:",
        "\"status\":402",
        "\"statuscode\":402",
        "\"status_code\":402",
        "code: 402",
        "error 402",
        "error: 402",
        "402 payment",
        "payment required",
        "insufficient balance",
        "insufficient credit",
        "insufficient funds",
        "insufficient quota",
        "insufficient_quota",
        "out of credit",
        "credit balance",
        "exceeded your current quota",
        "no credit left",
        "no credits left",
        "no credit remaining",
        "no credits remaining",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

fn rate_text(text: &str) -> bool {
    [
        "http 429",
        "status 429",
        "status: 429",
        "status_code: 429",
        "statuscode: 429",
        "status=429",
        "status_code=429",
        "\"status\": 429",
        "\"code\":429",
        "\"code\": 429",
        "\"status\":\"429\"",
        "\"code\":\"429\"",
        "429:",
        "\"status\":429",
        "\"statuscode\":429",
        "\"status_code\":429",
        "code: 429",
        "error 429",
        "error: 429",
        "429 too many",
        "429 rate",
        "too many requests",
        "rate limit",
        "ratelimit",
        "rate-limit",
        "rate_limit",
        "usage limit",
        "quota exceeded",
        "quota_exceeded",
        "quota exhausted",
        "quota limit",
        "out of quota",
        "resource exhausted",
        "resource_exhausted",
        "limit reached",
        "limit exceeded",
        "hit your limit",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

pub fn environment_refusal(output: &str) -> Option<String> {
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("BLOCKED by heavy-local-guard:") {
            let said = first_sentence(rest);
            if !said.is_empty() {
                return Some(said);
            }
        }
        if let Some(name) = trimmed.strip_suffix("is not installed on this host") {
            let said = first_sentence(name);
            if !said.is_empty() {
                return Some(format!("{said} is not installed on this host"));
            }
        }
    }
    None
}

fn first_sentence(text: &str) -> String {
    let said = text.split('.').next().unwrap_or_default();
    said.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn last_words(output: &str) -> String {
    let said = output
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    truncate(&said, SUMMARY_CHARS)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    text.chars().take(limit).collect()
}

pub fn diagnostic(output: &str) -> String {
    let text = output.trim();
    let tail = if text.chars().count() > ERROR_CHARS {
        let start = text.chars().count() - ERROR_CHARS;
        text.chars().skip(start).collect::<String>()
    } else {
        text.to_string()
    };
    last_words(&tail)
}

pub fn attempt_line(lane: &str, attempt: &Attempt, pr_url: Option<&str>, empty: bool) -> String {
    if let Some(pr_url) = pr_url {
        return format!(
            "lane {lane} finished after {:.0}s: {pr_url}",
            attempt.seconds
        );
    }
    let what = if empty {
        "with no output at all"
    } else {
        "with no pull request"
    };
    let words = last_words(&attempt.output);
    let base = format!(
        "lane {lane} exited {} after {:.0}s {what}",
        attempt.code, attempt.seconds
    );
    if words.is_empty() {
        base
    } else {
        format!("{base}; last output: {words}")
    }
}

pub fn pr_urls(output: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = output;
    const PREFIX: &str = "https://github.com/";
    while let Some(index) = rest.find(PREFIX) {
        let tail = &rest[index..];
        let end = tail
            .find(|c: char| {
                !(c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '-' | '.' | '_'))
            })
            .unwrap_or(tail.len());
        let url = &tail[..end];
        if is_pr_url(url) {
            found.push(url.to_string());
        }
        rest = &tail[end..];
    }
    found
}

fn is_pr_url(url: &str) -> bool {
    let parts: Vec<&str> = url.split('/').collect();
    parts.len() == 7
        && parts[5] == "pull"
        && !parts[6].is_empty()
        && parts[6].chars().all(|c| c.is_ascii_digit())
}

pub fn last_pr_url(output: &str) -> Option<String> {
    pr_urls(output).pop()
}

pub fn author_model(command: &str) -> Option<String> {
    let mut found: Option<&str> = None;
    let mut rest = command;
    while let Some(index) = rest.find("--model") {
        let tail = &rest[index..];
        let quoted = tail.starts_with("--model=");
        let after = if quoted { &tail[8..] } else { &tail[7..] };
        if !quoted && !after.starts_with(char::is_whitespace) {
            rest = after;
            continue;
        }
        let value = after
            .trim_start()
            .split(|c: char| {
                !(c.is_ascii_alphanumeric() || matches!(c, '.' | '/' | ':' | '+' | '-' | '_'))
            })
            .next()
            .unwrap_or_default();
        if !value.is_empty() {
            found = Some(value);
        }
        rest = after;
    }
    let model = found?.rsplit('/').next().unwrap_or_default().to_string();
    let family = model_family(&model)?;
    Some(format!("{family}/{model}"))
}

pub fn model_family(model: &str) -> Option<&'static str> {
    let name = model.trim().to_ascii_lowercase();
    let part = name.rsplit('/').next().unwrap_or_default();
    let families: [(&'static str, &[&str]); 7] = [
        ("deepseek", &["deepseek"]),
        (
            "openai",
            &["openai", "gpt", "chatgpt", "codex", "o1", "o3", "o4"],
        ),
        ("moonshotai", &["moonshotai", "moonshot", "kimi"]),
        ("zai", &["zai", "z-ai", "z.ai", "glm"]),
        ("google", &["google", "gemini"]),
        ("anthropic", &["anthropic", "claude"]),
        ("cursor", &["cursor", "composer"]),
    ];
    for (family, prefixes) in families {
        for prefix in prefixes {
            for candidate in [part, name.as_str()] {
                if let Some(rest) = candidate.strip_prefix(prefix) {
                    let boundary = rest.is_empty()
                        || rest.starts_with('-')
                        || rest.starts_with('.')
                        || rest.starts_with('_')
                        || rest.starts_with(':');
                    if boundary {
                        return Some(family);
                    }
                }
            }
        }
    }
    None
}

fn prepend_worker_rules(brief: &Path, home: &Path) -> Result<(), RunnerError> {
    let text = match std::fs::read_to_string(brief) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(RunnerError::Read { path: brief.display().to_string(), source }),
    };
    if text.contains("poteto-mode/worker.md") {
        return Ok(());
    }
    let gemini = home.join(".gemini/config/plugins/pstack/skills/poteto-mode/worker.md");
    let worker = if gemini.is_file() {
        Some(gemini)
    } else {
        let cache = home.join(".claude/plugins/cache/cursor-plugins/pstack");
        let mut versions: Vec<PathBuf> = std::fs::read_dir(cache)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("skills/poteto-mode/worker.md"))
            .filter(|path| path.is_file())
            .collect();
        versions.sort();
        versions.pop()
    };
    if let Some(worker) = worker {
        std::fs::write(brief, format!("Read {} before anything else.\n\n{text}", worker.display()))
            .map_err(|source| RunnerError::Write { path: brief.display().to_string(), source })?;
    }
    Ok(())
}

fn parse_timeout_seconds(value: Option<&str>) -> Option<u64> {
    let seconds = value?.trim().parse::<u64>().ok()?;
    (seconds > 0).then_some(seconds)
}

fn duration_label(seconds: u64) -> String {
    let minutes = seconds / 60;
    let remainder = seconds % 60;
    match (minutes, remainder) {
        (0, _) => format!("{remainder}s"),
        (minutes, 0) => format!("{minutes}m"),
        (minutes, remainder) => format!("{minutes}m{remainder}s"),
    }
}

fn time_budget_line(seconds: u64, deadline: &str) -> String {
    let deadline = deadline.trim();
    let deadline_clause = if deadline.is_empty() {
        String::new()
    } else {
        format!(", hard timeout at {deadline}")
    };
    format!(
        "{TIME_BUDGET_PREFIX} {} ({seconds}s{deadline_clause}). Pace your work and commit/verify before the deadline.",
        duration_label(seconds)
    )
}

fn ensure_time_budget(
    brief: &Path,
    raw_seconds: Option<&str>,
    deadline: &str,
) -> Result<(), RunnerError> {
    let Some(seconds) = parse_timeout_seconds(raw_seconds) else {
        return Ok(());
    };
    let text = match std::fs::read_to_string(brief) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(RunnerError::Read {
                path: brief.display().to_string(),
                source,
            })
        }
    };
    if text.lines().any(|line| line.starts_with(TIME_BUDGET_PREFIX)) {
        return Ok(());
    }
    let line = time_budget_line(seconds, deadline);
    let mut body = text;
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(&line);
    body.push('\n');
    std::fs::write(brief, body).map_err(|source| RunnerError::Write {
        path: brief.display().to_string(),
        source,
    })
}

fn append_time_budget(brief: &Path) -> Result<(), RunnerError> {
    let seconds = std::env::var(TIMEOUT_SECONDS_ENV).ok();
    let deadline = std::env::var(DEADLINE_UTC_ENV).unwrap_or_default();
    ensure_time_budget(brief, seconds.as_deref(), &deadline)
}

pub fn lane_brief(command: &str, brief: &Path, value: Option<&str>) -> (String, Option<PathBuf>) {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return (command.to_string(), None);
    };
    let command = format!("export {AUTHOR_MARKER}={value}; {command}");
    let name = brief
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    if name.is_empty() || !command.contains(&name) {
        return (command, None);
    }
    let text = std::fs::read_to_string(brief).unwrap_or_default();
    let path = temp_brief(&name);
    let body = format!(
        "{}\n\n{}\n",
        text.trim_end_matches('\n'),
        AUTHOR_BRIEF_LINE.replace("{}", value)
    );
    if std::fs::write(&path, body).is_err() {
        eprintln!(
            "plan-pick: cannot add the Author model line to the brief: {}",
            path.display()
        );
        return (command, None);
    }
    (
        command.replace(&name, &path.display().to_string()),
        Some(path),
    )
}

fn temp_brief(name: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or_default();
    std::env::temp_dir().join(format!("{name}.author-{}-{stamp}.txt", std::process::id()))
}

fn drop_brief(path: &Option<PathBuf>) {
    if let Some(path) = path {
        let _ = std::fs::remove_file(path);
    }
}

pub fn repo_root() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(root) = std::env::var_os("TOKEN_LADDER_ROOT") {
        candidates.push(PathBuf::from(root));
    }
    if let Some(dir) = config_beside_exe().as_deref().and_then(Path::parent) {
        candidates.push(dir.to_path_buf());
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".."));
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd);
    }
    candidates
        .into_iter()
        .map(|path| path.canonicalize().unwrap_or(path))
        .find(|path| path.join("config.json").is_file())
}

const SCOPE_ARGS: [&str; 7] = [
    "--user",
    "--scope",
    "-p",
    "CPUQuota=200%",
    "-p",
    "MemoryMax=4G",
    "--",
];

fn systemd_scope_available() -> bool {
    if std::env::var_os("PLAN_PICK_NO_SYSTEMD_RUN").is_some() {
        return false;
    }
    let mut version = Command::new("systemd-run");
    version.args(["--user", "--version"]).stdin(Stdio::null());
    if !crate::usage::run_with_timeout(&mut version, None, std::time::Duration::from_secs(2))
        .is_some_and(|output| output.status.success())
    {
        return false;
    }
    let mut probe = Command::new("systemd-run");
    probe.args(SCOPE_ARGS).arg("true").stdin(Stdio::null());
    crate::usage::run_with_timeout(&mut probe, None, std::time::Duration::from_secs(2))
        .is_some_and(|output| output.status.success())
}

fn worker_command(command: &str) -> Command {
    let mut worker = if systemd_scope_available() {
        let mut scope = Command::new("systemd-run");
        scope.args(SCOPE_ARGS).arg("bash");
        scope
    } else {
        Command::new("bash")
    };
    worker
        .args([
            "-c",
            "if command -v timeout >/dev/null 2>&1; then exec timeout --kill-after=30 2700 bash -c \"$1\"; else exec bash -c \"$1\"; fi",
            "bash",
        ])
        .arg(format!("{{ {command}; }} 2>&1"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for name in REMOVED_NAMES {
        worker.env_remove(name);
    }
    let detached = std::env::var(WORKER_MARKER).as_deref() == Ok("1");
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy().to_string();
        if detached && matches!(name.as_str(), "MULTIBOT_SESSION_ID" | "MULTIBOT_BIN") {
            continue;
        }
        if REMOVED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            worker.env_remove(&name);
        }
    }
    worker.env(WORKER_MARKER, "1");
    worker
}

fn run_worker(command: &str) -> Result<Attempt, RunnerError> {
    let started = std::time::Instant::now();
    let mut child = worker_command(command)
        .spawn()
        .map_err(RunnerError::Spawn)?;
    let mut output = String::new();
    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    print!("{line}");
                    let _ = std::io::stdout().flush();
                    output.push_str(&line);
                }
                Err(_) => break,
            }
        }
    }
    let status = child.wait().map_err(RunnerError::Spawn)?;
    Ok(Attempt {
        code: status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(FAILED_EXIT.into()),
        output,
        seconds: started.elapsed().as_secs_f64(),
    })
}

pub fn caller_name() -> String {
    match std::env::var(CALLER_MARKER).ok().filter(|name| !name.is_empty()) {
        Some(name) => name,
        None => std::env::current_dir()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "unknown".to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn launch_row(
    at: f64,
    lane: Option<&str>,
    rung: &RungContext,
    caller: &str,
    outcome: Outcome,
    exit: Option<i32>,
    pr_url: Option<&str>,
    reason: &str,
) -> Value {
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    serde_json::json!({
        "at": at,
        "lane": lane,
        "rung": rung.rung.as_str(),
        "rung_source": rung.source,
        "rung_reason": rung.reason,
        "caller": caller,
        "cwd": cwd,
        "outcome": outcome.as_str(),
        "exit_code": exit,
        "pr_url": pr_url,
        "reason": reason,
    })
}

pub fn append_launch(path: &Path, row: &Value) -> Result<(), RunnerError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| RunnerError::Write {
            path: parent.display().to_string(),
            source,
        })?;
    }
    let text = serde_json::to_string(row).map_err(|source| RunnerError::Parse {
        path: path.display().to_string(),
        source,
    })?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|source| RunnerError::Write {
            path: path.display().to_string(),
            source,
        })?;
    file.write_all(format!("{text}\n").as_bytes())
        .map_err(|source| RunnerError::Write {
            path: path.display().to_string(),
            source,
        })
}

fn read_object(path: &Path) -> Result<Map<String, Value>, RunnerError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(source) => {
            return Err(RunnerError::Read {
                path: path.display().to_string(),
                source,
            })
        }
    };
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Ok(Map::new()),
        Err(_) => Ok(Map::new()),
    }
}

fn write_object(path: &Path, object: &Map<String, Value>) -> Result<(), RunnerError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| RunnerError::Write {
            path: parent.display().to_string(),
            source,
        })?;
    }
    let text = serde_json::to_string(&Value::Object(object.clone())).map_err(|source| {
        RunnerError::Parse {
            path: path.display().to_string(),
            source,
        }
    })?;
    let temp = PathBuf::from(format!("{}.tmp", path.display()));
    std::fs::write(&temp, text).map_err(|source| RunnerError::Write {
        path: temp.display().to_string(),
        source,
    })?;
    std::fs::rename(&temp, path).map_err(|source| RunnerError::Write {
        path: path.display().to_string(),
        source,
    })
}

pub fn read_attempts(path: &Path) -> Result<Map<String, Value>, RunnerError> {
    read_object(path)
}

fn read_limits(path: &Path) -> Result<Limits, RunnerError> {
    let object = read_object(path)?;
    Ok(object
        .into_iter()
        .filter_map(|(name, value)| {
            serde_json::from_value::<crate::config::LimitEntry>(value)
                .ok()
                .map(|entry| (name, entry))
        })
        .collect())
}

pub fn record_attempt(path: &Path, job: &str, record: AttemptRecord) -> Result<(), RunnerError> {
    let mut object = read_object(path)?;
    let value = serde_json::to_value(&record).map_err(|source| RunnerError::Parse {
        path: path.display().to_string(),
        source,
    })?;
    object.insert(job.to_string(), value);
    write_object(path, &object)
}

fn record_no_lane(path: &Path, job: &str, now: f64, rung: &RungContext) -> Result<(), RunnerError> {
    let object = read_object(path)?;
    if let Some(prior) = object.get(job).and_then(|value| value.as_object()) {
        if prior.get("failure").and_then(Value::as_str) == Some("work") {
            return Ok(());
        }
    }
    record_attempt(
        path,
        job,
        AttemptRecord {
            event: Some("finish".to_string()),
            exit_code: Some(NO_LANE_EXIT.into()),
            pr_url: None,
            failure: Some("lane".to_string()),
            rung: Some(rung.rung.as_str().to_string()),
            finished_at: Some(now),
        },
    )
}

pub fn mark_limited(
    path: &Path,
    lane: &str,
    hours: f64,
    now: f64,
    reason: &str,
    source: &str,
    error_line: &str,
) -> Result<f64, RunnerError> {
    let until = now + hours.max(0.0) * 3600.0;
    let error_line = error_line.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut object = read_object(path)?;
    object.remove(&format!("{lane}:reason"));
    object.remove(&format!("{lane}:floor"));
    object.insert(
        lane.to_string(),
        serde_json::json!({
            "until": until,
            "reason": reason.trim(),
            "source": source,
            "error_line": truncate(&error_line, SUMMARY_CHARS),
        }),
    );
    write_object(path, &object)?;
    Ok(until)
}

pub fn set_credit(
    path: &Path,
    lane: &str,
    usd: f64,
    at: f64,
    source: &str,
) -> Result<(), RunnerError> {
    let mut object = read_object(path)?;
    object.insert(
        lane.to_string(),
        serde_json::json!({
            "usd": usd,
            "at": at,
            "source": source.trim(),
        }),
    );
    write_object(path, &object)
}

pub fn until_text(until: f64, now: f64) -> String {
    let stamp = iso_stamp(until as i64);
    if (until as i64) / 86_400 == (now as i64) / 86_400 {
        return format!("{} UTC", stamp.get(11..16).unwrap_or(&stamp));
    }
    format!("{} UTC", stamp.get(..16).unwrap_or(&stamp).replace('T', " "))
}

pub fn resolve_rung(
    brief_text: &str,
    attempts: &Map<String, Value>,
    job: &str,
) -> Result<RungContext, RunnerError> {
    let base = RungContext::from_brief(brief_text, Rung::Medium)
        .map_err(|error| RunnerError::Message(error.to_string()))?;
    let prior = attempts
        .get(job)
        .and_then(|value| serde_json::from_value::<AttemptRecord>(value.clone()).ok())
        .unwrap_or_default();
    if !prior.is_work_failure() {
        return Ok(base);
    }
    let prior_rung = prior.climbed_before().unwrap_or(base.rung);
    let next = |rung: Rung| {
        let index = RUNGS.iter().position(|item| *item == rung).unwrap_or_default();
        RUNGS[(index + 1).min(RUNGS.len() - 1)]
    };
    let climbed = next(prior_rung);
    let chosen = if climbed > base.rung { climbed } else { base.rung };
    Ok(RungContext {
        rung: chosen,
        source: "climb".to_string(),
        reason: format!("rung {prior_rung} -> {chosen} (prior run failed)"),
    })
}

pub fn job_key(brief_text: &str) -> String {
    match ticket_line(brief_text) {
        Some(ticket) => format!("ticket:{ticket}"),
        None => format!("brief:{}", hex(&sha256(brief_text.as_bytes()))),
    }
}

fn ticket_line(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix("Ticket:")?;
        let ticket = rest.split_whitespace().next().unwrap_or_default();
        Some(ticket.to_string())
    })
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const SHA256_H: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state = SHA256_H;
    let mut message = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bits.to_be_bytes());
    for chunk in message.chunks(64) {
        let mut schedule = [0u32; 64];
        for (index, word) in chunk.chunks(4).enumerate() {
            schedule[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let a = schedule[index - 15];
            let b = schedule[index - 2];
            let s0 = a.rotate_right(7) ^ a.rotate_right(18) ^ (a >> 3);
            let s1 = b.rotate_right(17) ^ b.rotate_right(19) ^ (b >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(s1);
        }
        let mut a = state;
        for index in 0..64 {
            let s1 = a[4].rotate_right(6) ^ a[4].rotate_right(11) ^ a[4].rotate_right(25);
            let ch = (a[4] & a[5]) ^ (!a[4] & a[6]);
            let t1 = a[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(schedule[index]);
            let s0 = a[0].rotate_right(2) ^ a[0].rotate_right(13) ^ a[0].rotate_right(22);
            let maj = (a[0] & a[1]) ^ (a[0] & a[2]) ^ (a[1] & a[2]);
            let t2 = s0.wrapping_add(maj);
            a[7] = a[6];
            a[6] = a[5];
            a[5] = a[4];
            a[4] = a[3].wrapping_add(t1);
            a[3] = a[2];
            a[2] = a[1];
            a[1] = a[0];
            a[0] = t1.wrapping_add(t2);
        }
        for (slot, value) in state.iter_mut().zip(a.iter()) {
            *slot = (*slot).wrapping_add(*value);
        }
    }
    let mut out = [0u8; 32];
    for (index, word) in state.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn credit_names(cfg: &Config) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for lane in &cfg.lanes {
        for name in [Some(&lane.lane), lane.pool.as_ref(), lane.credit.as_ref()]
            .into_iter()
            .flatten()
        {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
    }
    names
}

pub fn stamp_or_now(text: Option<&str>, now: f64) -> Result<f64, RunnerError> {
    let Some(text) = text else {
        return Ok(now);
    };
    let trimmed = text.trim();
    let stamp = parse_stamp(trimmed)
        .or_else(|| parse_stamp(&with_seconds(trimmed)))
        .ok_or_else(|| RunnerError::Message(format!("cannot read the time {text}")))?;
    Ok(stamp as f64)
}

fn with_seconds(text: &str) -> String {
    let Some(split) = text.find('T') else {
        return text.to_string();
    };
    let rest = &text[split + 1..];
    let zone = rest
        .find(['Z', '+', '-'])
        .unwrap_or(rest.len());
    let clock = &rest[..zone];
    if clock.matches(':').count() == 1 {
        format!("{}T{clock}:00{}", &text[..split], &rest[zone..])
    } else {
        text.to_string()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn worker_rules_prepend_once_from_either_pstack_installation() {
        let root = std::env::temp_dir().join(format!("plan-pick-worker-rules-{}", std::process::id()));
        for install in [
            ".gemini/config/plugins/pstack/skills/poteto-mode/worker.md",
            ".claude/plugins/cache/cursor-plugins/pstack/0.15.43/skills/poteto-mode/worker.md",
        ] {
            let home = root.join(if install.starts_with(".gemini") { "gemini" } else { "claude" });
            let worker = home.join(install);
            std::fs::create_dir_all(worker.parent().unwrap()).unwrap();
            std::fs::write(&worker, "worker rules").unwrap();
            let brief = home.join("brief.txt");
            std::fs::write(&brief, "Ticket: VSTA-379\nRung: hard\n").unwrap();
            prepend_worker_rules(&brief, &home).unwrap();
            let expected = format!("Read {} before anything else.\n\nTicket: VSTA-379\nRung: hard\n", worker.display());
            assert_eq!(std::fs::read_to_string(&brief).unwrap(), expected);
            prepend_worker_rules(&brief, &home).unwrap();
            assert_eq!(std::fs::read_to_string(&brief).unwrap(), expected);
            std::fs::write(&brief, "Read /another/pstack/skills/poteto-mode/worker.md before anything else.\n").unwrap();
            prepend_worker_rules(&brief, &home).unwrap();
            assert_eq!(std::fs::read_to_string(&brief).unwrap(), "Read /another/pstack/skills/poteto-mode/worker.md before anything else.\n");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn worker_rules_are_a_noop_without_pstack_or_a_brief() {
        let root = std::env::temp_dir().join(format!("plan-pick-no-worker-rules-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let brief = root.join("brief.txt");
        prepend_worker_rules(&brief, &root).unwrap();
        assert!(!brief.exists());
        std::fs::write(&brief, "original brief\n").unwrap();
        prepend_worker_rules(&brief, &root).unwrap();
        assert_eq!(std::fs::read_to_string(&brief).unwrap(), "original brief\n");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn worker_wrapper_preserves_output_quoting_and_exit_status() {
        for code in [0, 42, 124, 130] {
            let output = worker_command(&format!(
                "printf '%s\\n' 'worker $HOME \"quoted\"'; printf '%s\\n' 'stderr' >&2; exit {code}"
            ))
            .output()
            .unwrap();
            assert_eq!(output.status.code(), Some(code));
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                "worker $HOME \"quoted\"\nstderr\n"
            );
        }
    }

    #[test]
    fn sha256_matches_the_reference_digests() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn job_key_prefers_the_ticket_line_then_the_brief_digest() {
        assert_eq!(job_key("Ticket: VSTA-343 (link)\n"), "ticket:VSTA-343");
        assert!(job_key("Rung: medium\n").starts_with("brief:"));
        assert_ne!(job_key("Rung: light\n"), job_key("Rung: hard\n"));
    }

    #[test]
    fn author_model_names_the_family_of_each_lane() {
        assert_eq!(
            author_model("pi --provider opencode-go --model deepseek-v4.1-flash").as_deref(),
            Some("deepseek/deepseek-v4.1-flash")
        );
        assert_eq!(
            author_model("pi --provider vercel --model zai/glm-5.3-flash").as_deref(),
            Some("zai/glm-5.3-flash")
        );
        assert_eq!(
            author_model("hax --model=gpt-6.1-sol --effort=high").as_deref(),
            Some("openai/gpt-6.1-sol")
        );
        assert_eq!(
            author_model("cursor-agent --model composer-2.5").as_deref(),
            Some("cursor/composer-2.5")
        );
        assert_eq!(
            author_model("agy --model gemini-4-neon-high").as_deref(),
            Some("google/gemini-4-neon-high")
        );
        assert_eq!(author_model("bash run-nothing"), None);
        assert_eq!(author_model("pi --model mystery-9"), None);
    }

    #[test]
    fn configured_claude_command_reports_the_anthropic_author_model() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../config.json");
        let cfg = Config::load(&path).unwrap();
        let claude = cfg.lane("claude").unwrap();
        let command = &claude.command;
        assert!(command.contains("claude-opus-5-6"), "{command}");
        assert_eq!(
            author_model(command).as_deref(),
            Some("anthropic/claude-opus-5-6")
        );
        let plan = cfg.plans.iter().find(|plan| plan.name.as_str() == "Claude").unwrap();
        assert!(plan
            .included_models
            .iter()
            .any(|model| model.as_str() == "Claude Opus 5.6"));
    }

    #[test]
    fn time_budget_line_formats_minutes_seconds_and_optional_deadline() {
        assert_eq!(
            time_budget_line(1200, "2026-11-24T12:00:00Z"),
            "Time budget: 20m (1200s, hard timeout at 2026-11-24T12:00:00Z). Pace your work and commit/verify before the deadline."
        );
        assert_eq!(
            time_budget_line(60, ""),
            "Time budget: 1m (60s). Pace your work and commit/verify before the deadline."
        );
        assert_eq!(
            time_budget_line(90, " 2026-11-24T12:00:00Z "),
            "Time budget: 1m30s (90s, hard timeout at 2026-11-24T12:00:00Z). Pace your work and commit/verify before the deadline."
        );
        assert_eq!(
            time_budget_line(42, ""),
            "Time budget: 42s (42s). Pace your work and commit/verify before the deadline."
        );
    }

    #[test]
    fn ensure_time_budget_appends_once_and_ignores_missing_or_invalid_seconds() {
        let dir = std::env::temp_dir().join(format!("token-ladder-time-budget-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let brief = dir.join("brief.txt");
        std::fs::write(&brief, "Ticket: VSTA-484\n").unwrap();
        ensure_time_budget(&brief, Some("1200"), "2026-11-24T12:00:00Z").unwrap();
        let expected = "Ticket: VSTA-484\nTime budget: 20m (1200s, hard timeout at 2026-11-24T12:00:00Z). Pace your work and commit/verify before the deadline.\n";
        assert_eq!(std::fs::read_to_string(&brief).unwrap(), expected);
        ensure_time_budget(&brief, Some("1200"), "2026-11-24T12:00:00Z").unwrap();
        let second = std::fs::read_to_string(&brief).unwrap();
        assert_eq!(second, expected);
        assert_eq!(second.matches(TIME_BUDGET_PREFIX).count(), 1);
        let no_newline = dir.join("no-newline.txt");
        std::fs::write(&no_newline, "Ticket: VSTA-484").unwrap();
        ensure_time_budget(&no_newline, Some("42"), "").unwrap();
        assert_eq!(
            std::fs::read_to_string(&no_newline).unwrap(),
            "Ticket: VSTA-484\nTime budget: 42s (42s). Pace your work and commit/verify before the deadline.\n"
        );
        let untouched = dir.join("untouched.txt");
        for raw in [None, Some(""), Some("0"), Some("abc"), Some("-5")] {
            std::fs::write(&untouched, "Ticket: VSTA-484\n").unwrap();
            ensure_time_budget(&untouched, raw, "2026-11-24T12:00:00Z").unwrap();
            assert_eq!(
                std::fs::read_to_string(&untouched).unwrap(),
                "Ticket: VSTA-484\n"
            );
        }
        let missing = dir.join("missing.txt");
        ensure_time_budget(&missing, Some("1200"), "").unwrap();
        assert!(!missing.exists());
        for name in [TIMEOUT_SECONDS_ENV, DEADLINE_UTC_ENV] {
            assert!(!REMOVED_NAMES.contains(&name));
            assert!(!REMOVED_PREFIXES.iter().any(|prefix| name.starts_with(prefix)));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn limit_kind_separates_credit_rate_and_silence() {
        assert_eq!(
            limit_kind(1, "402 payment required", false),
            Some(LimitKind::Credit)
        );
        assert_eq!(
            limit_kind(1, "429 rate limit exceeded", false),
            Some(LimitKind::Rate)
        );
        assert_eq!(
            limit_kind(1, "RESOURCE_EXHAUSTED", false),
            Some(LimitKind::Rate)
        );
        assert_eq!(limit_kind(0, "", true), Some(LimitKind::Silent));
        assert_eq!(limit_kind(1, "tests failed", false), None);
        assert_eq!(limit_kind(0, "opened a pr about quota", false), None);
        assert_eq!(LimitKind::Credit.hours(&Config::default()), 12.0);
        assert_eq!(LimitKind::Rate.hours(&Config::default()), 1.0);
    }

    #[test]
    fn limit_kind_ignores_local_timeouts_and_signal_kills() {
        for code in [124, 130, 137, 143] {
            for output in ["402 payment required", "429 rate limit exceeded"] {
                assert_eq!(limit_kind(code, output, false), None, "exit {code}");
            }
        }
    }

    #[test]
    fn detect_limit_distinguishes_empty_timeouts_from_silent_exits() {
        for code in [124, 130, 137, 143] {
            assert_eq!(detect_limit(code, "", true), None, "exit {code}");
        }
        for code in [0, 1] {
            assert_eq!(
                detect_limit(code, "", true),
                Some((LimitKind::Silent, String::new())),
                "exit {code}"
            );
        }
    }

    #[test]
    fn limit_kind_ignores_normal_transcript_events_and_numbers() {
        for output in [
            r#"{"type":"result","outcome":"interrupted","elapsed_ms":2699402}"#,
            r#"{"type":"turn_start"}"#,
            r#"{"type":"tool_execution_update","toolName":"bash","args":{"command":"CPUQuota=200% timeout 1500 # 402 429"}}"#,
            r#"{"type":"tool_result","is_error":true,"content":"HTTP 402 Payment Required in unit test fixture"}"#,
            "CPUQuota=200% elapsed_ms=2699429 call_402 git_429 line 402",
        ] {
            assert_eq!(limit_kind(1, output, false), None, "{output}");
        }
        let output = format!(
            "HTTP 402 Payment Required\n{}",
            "{\"type\":\"turn_end\"}\n".repeat(51)
        );
        assert_eq!(limit_kind(1, &output, false), None);
    }

    #[test]
    fn detect_limit_returns_the_provider_error_not_the_last_event() {
        for (line, kind, expected) in [
            (
                "402 payment required",
                LimitKind::Credit,
                "402 payment required",
            ),
            ("HTTP 402", LimitKind::Credit, "HTTP 402"),
            ("status: 402", LimitKind::Credit, "status: 402"),
            (
                "429 rate limit exceeded",
                LimitKind::Rate,
                "429 rate limit exceeded",
            ),
            ("RESOURCE_EXHAUSTED", LimitKind::Rate, "RESOURCE_EXHAUSTED"),
            (
                r#"{"type":"error","error":"insufficient balance"}"#,
                LimitKind::Credit,
                "insufficient balance",
            ),
            (
                r#"{"type":"message_end","stopReason":"error","errorMessage":"429 Too Many Requests"}"#,
                LimitKind::Rate,
                "429 Too Many Requests",
            ),
            (
                r#"{"type":"result","outcome":"error","message":"Payment Required"}"#,
                LimitKind::Credit,
                "Payment Required",
            ),
            (
                r#"{"type":"message_end","stop_reason":"error","error_message":"quota_exceeded"}"#,
                LimitKind::Rate,
                "quota_exceeded",
            ),
            (
                r#"{"error":{"message":"insufficient funds"}}"#,
                LimitKind::Credit,
                r#"{"message":"insufficient funds"}"#,
            ),
        ] {
            let output = format!("{line}\n{{\"type\":\"turn_start\"}}\n");
            assert_eq!(
                detect_limit(1, &output, false),
                Some((kind, expected.to_string())),
                "{line}"
            );
            assert_eq!(detect_limit(0, &output, false), None);
        }
        assert_eq!(
            detect_limit(0, "", true),
            Some((LimitKind::Silent, String::new()))
        );
        assert_eq!(
            detect_limit(1, "HTTP 402\nHTTP 429", false),
            Some((LimitKind::Rate, "HTTP 429".to_string()))
        );
    }

    #[test]
    fn detect_limit_reads_real_pi_provider_errors() {
        let output = include_str!("../../tests/fixtures/pi-opencode-429.jsonl");
        let expected = r#"429: {"type":"rate_limit_error","message":"Rate limit exceeded. Please try again later."}"#;
        assert_eq!(
            detect_limit(1, output, false),
            Some((LimitKind::Rate, expected.to_string()))
        );
    }

    #[test]
    fn detect_limit_reads_nested_pi_errors_without_scanning_tool_output() {
        for event in ["message_start", "message_end", "turn_end", "agent_end"] {
            for stop_field in ["stopReason", "stop_reason"] {
                for error_field in ["errorMessage", "error_message", "error"] {
                    let mut message = serde_json::json!({
                        "role": "assistant",
                        "content": [{"type": "text", "text": "HTTP 429"}],
                    });
                    message[stop_field] = serde_json::json!("error");
                    message[error_field] = serde_json::json!("402 Payment Required");
                    let mut object = serde_json::json!({"type": event});
                    if event == "agent_end" {
                        object["messages"] = serde_json::json!([
                            {"role": "assistant", "stopReason": "error", "errorMessage": "HTTP 429"},
                            message,
                            {"role": "assistant", "stopReason": "stop", "content": "HTTP 429"},
                            {"role": "toolResult", "stopReason": "error", "errorMessage": "HTTP 429"},
                        ]);
                    } else {
                        object["message"] = message;
                    }
                    object["toolResults"] = serde_json::json!([{"content": "HTTP 429"}]);
                    assert_eq!(
                        detect_limit(1, &object.to_string(), false),
                        Some((LimitKind::Credit, "402 Payment Required".to_string())),
                        "{object}"
                    );
                }
            }
        }
        for line in [
            r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"stop","content":"HTTP 402 Payment Required"},"toolResults":[{"content":"HTTP 402 Payment Required"}]}"#,
            r#"{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"","content":"HTTP 402","args":{"command":"HTTP 402"},"stdout":"HTTP 402"}}"#,
            r#"{"type":"agent_end","messages":[{"role":"toolResult","stopReason":"error","errorMessage":"HTTP 402"}]}"#,
            r#"{"type":"turn_end","error":"tool failed","message":{"role":"assistant","stopReason":"stop","content":"HTTP 402"},"toolResults":[{"content":"HTTP 402"}]}"#,
        ] {
            assert_eq!(detect_limit(1, line, false), None, "{line}");
        }
    }

    #[test]
    fn detect_limit_reads_final_retry_errors() {
        for event in [
            serde_json::json!({"type": "auto_retry_end", "success": false, "attempt": 3}),
            serde_json::json!({"type": "auto_retry_end"}),
            serde_json::json!({"success": false}),
        ] {
            for field in ["finalError", "final_error"] {
                let mut object = event.clone();
                object[field] = serde_json::json!("insufficient balance");
                assert_eq!(
                    detect_limit(1, &object.to_string(), false),
                    Some((LimitKind::Credit, "insufficient balance".to_string())),
                    "{object}"
                );
            }
        }
        assert_eq!(
            detect_limit(
                1,
                r#"{"type":"tool_result","success":true,"finalError":"HTTP 402"}"#,
                false
            ),
            None
        );
    }

    #[test]
    fn detect_limit_reads_numeric_status_only_errors() {
        for (status, kind) in [(402, LimitKind::Credit), (429, LimitKind::Rate)] {
            for event in [
                serde_json::json!({"type": "error"}),
                serde_json::json!({"outcome": "error"}),
                serde_json::json!({"stopReason": "error"}),
                serde_json::json!({"stop_reason": "error"}),
            ] {
                for field in ["status", "statusCode", "status_code", "code"] {
                    let mut object = event.clone();
                    object[field] = serde_json::json!(status);
                    assert_eq!(
                        detect_limit(1, &object.to_string(), false),
                        Some((kind, format!("status: {status}"))),
                        "{object}"
                    );
                    let error = serde_json::json!({field: status});
                    let object = serde_json::json!({"type": "error", "error": error});
                    assert_eq!(
                        detect_limit(1, &object.to_string(), false),
                        Some((kind, error.to_string())),
                        "{object}"
                    );
                }
            }
        }
    }

    #[test]
    fn detect_limit_reads_contextual_status_and_openai_quota_errors() {
        for (status, kind) in [(402, LimitKind::Credit), (429, LimitKind::Rate)] {
            for text in [
                format!("status={status}"),
                format!("status_code={status}"),
                format!("\"status\": {status}"),
                format!("\"code\":{status}"),
                format!("\"code\": {status}"),
                format!("\"status\":\"{status}\""),
                format!("\"code\":\"{status}\""),
                format!("{status}: provider rejected request"),
            ] {
                assert_eq!(
                    detect_limit(1, &text, false),
                    Some((kind, text.clone())),
                    "{text}"
                );
            }
        }
        for text in ["insufficient_quota", "You exceeded your current quota"] {
            assert_eq!(
                detect_limit(1, text, false),
                Some((LimitKind::Credit, text.to_string())),
                "{text}"
            );
        }
    }

    #[test]
    fn detect_limit_never_scans_tool_or_turn_start_errors() {
        for event in [
            "tool_call",
            "tool_result",
            "tool_execution_update",
            "turn_start",
        ] {
            for status in [402, 429] {
                let object = serde_json::json!({
                    "type": event,
                    "outcome": "error",
                    "stopReason": "error",
                    "status": status,
                    "error": {"status": status, "message": format!("{status}: failure")},
                    "message": format!("status={status}"),
                });
                assert_eq!(detect_limit(1, &object.to_string(), false), None, "{object}");
            }
        }
        for line in [
            r#"{"type":"result","outcome":"interrupted","status":429,"error":{"status":402}}"#,
            r#"{"type":"error","elapsed_ms":2699402}"#,
            r#"{"status":429}"#,
            r#"{"type":"error","status":200,"code":2699402}"#,
        ] {
            assert_eq!(detect_limit(1, line, false), None, "{line}");
        }
    }

    #[test]
    fn detect_limit_reads_compact_json_status_codes() {
        for (code, kind) in [(402, LimitKind::Credit), (429, LimitKind::Rate)] {
            for field in ["status", "statusCode", "status_code"] {
                let error = serde_json::json!({field: code});
                let object = serde_json::json!({"type": "error", "error": error});
                assert_eq!(
                    detect_limit(1, &object.to_string(), false),
                    Some((kind, error.to_string())),
                    "{object}"
                );
            }
        }
    }

    #[test]
    fn detect_limit_ignores_transcript_content_even_when_tools_fail() {
        for event in [
            "session",
            "turn_start",
            "turn_boundary",
            "turn_end",
            "turn_usage",
            "user",
            "assistant",
            "tool_call",
            "tool_result",
            "tool_execution_start",
            "tool_execution_update",
            "tool_execution_end",
            "message_start",
            "message_update",
            "message_end",
            "agent_start",
            "agent_end",
            "agent_settled",
            "result",
        ] {
            let mut object = serde_json::json!({
                "type": event,
                "isError": true,
                "message": "HTTP 402 Payment Required",
                "content": "429 Too Many Requests",
                "args": {"command": "CPUQuota=200% HTTP 402"},
            });
            assert_eq!(detect_limit(1, &object.to_string(), false), None, "{event}");
            object["error"] = Value::Null;
            object["errorMessage"] = Value::String(String::new());
            object["error_message"] = serde_json::json!({});
            assert_eq!(detect_limit(1, &object.to_string(), false), None, "{event}");
            object["error"] = Value::String("insufficient balance".to_string());
            let expected = match event {
                "tool_call" | "tool_result" | "tool_execution_update" | "turn_start" => None,
                _ => Some((LimitKind::Credit, "insufficient balance".to_string())),
            };
            assert_eq!(
                detect_limit(1, &object.to_string(), false),
                expected,
                "{event}"
            );
            object["outcome"] = Value::String("interrupted".to_string());
            assert_eq!(detect_limit(1, &object.to_string(), false), None, "{event}");
        }
        for line in [
            r#"{"type":"tool_result","isError":true,"content":"HTTP 402"}"#,
            r#"{"type":"tool_execution_update","outcome":"error","args":{"command":"HTTP 402"},"stdout":"429 Too Many Requests","message":"pytest failed"}"#,
            r#"{"type":"tool_call","error":"tool failed","args":{"command":"HTTP 402"}}"#,
        ] {
            assert_eq!(detect_limit(1, line, false), None, "{line}");
        }
    }

    #[test]
    fn detect_limit_bounds_the_tail_by_non_empty_lines_and_bytes() {
        let turns = "{\"type\":\"turn_end\"}\n\n \n";
        let output = format!("HTTP 402\n{}", turns.repeat(39));
        assert_eq!(
            detect_limit(1, &output, false),
            Some((LimitKind::Credit, "HTTP 402".to_string()))
        );
        let output = format!("HTTP 402\n{}", turns.repeat(40));
        assert_eq!(detect_limit(1, &output, false), None);
        let output = format!("HTTP 402\n{}\n", "x".repeat(ERROR_CHARS * 4));
        assert_eq!(detect_limit(1, &output, false), None);
        let output = format!("{}HTTP 402", "x".repeat(ERROR_CHARS * 4));
        assert_eq!(detect_limit(1, &output, false), None);
        let output = format!(
            "{{\"type\":\"tool_result\",\"content\":\"{}HTTP 402\"}}\n{{\"type\":\"turn_end\"}}",
            "é".repeat(ERROR_CHARS * 4)
        );
        assert_eq!(detect_limit(1, &output, false), None);
        let output = format!("{}\nHTTP 429\n", "é".repeat(ERROR_CHARS * 4));
        assert_eq!(
            detect_limit(1, &output, false),
            Some((LimitKind::Rate, "HTTP 429".to_string()))
        );
    }

    #[test]
    fn detect_limit_recognizes_contextual_http_and_quota_errors() {
        for (code, kind) in [(402, LimitKind::Credit), (429, LimitKind::Rate)] {
            for prefix in [
                "HTTP",
                "status",
                "status:",
                "status_code:",
                "statuscode:",
                "code:",
                "error",
                "error:",
            ] {
                let text = format!("{prefix} {code}");
                assert_eq!(
                    detect_limit(1, &text, false),
                    Some((kind, text.clone())),
                    "{text}"
                );
            }
        }
        for text in [
            "rate_limit",
            "quota exceeded",
            "quota_exceeded",
            "quota exhausted",
            "quota limit",
            "out of quota",
            "resource exhausted",
        ] {
            assert_eq!(
                detect_limit(1, text, false),
                Some((LimitKind::Rate, text.to_string())),
                "{text}"
            );
        }
        for text in [
            "402",
            "429",
            "quota",
            "CPUQuota=200%",
            "timestamp 1795429402",
            "line 402 call_429",
        ] {
            assert_eq!(detect_limit(1, text, false), None, "{text}");
        }
    }

    #[test]
    fn environment_refusal_reads_every_refusal_shape() {
        assert_eq!(
            environment_refusal("BLOCKED by heavy-local-guard: agy is not a worker").as_deref(),
            Some("agy is not a worker")
        );
        assert_eq!(
            environment_refusal("cursor-agent is not installed on this host").as_deref(),
            Some("cursor-agent is not installed on this host")
        );
        assert_eq!(environment_refusal("all good"), None);
    }

    #[test]
    fn pr_urls_reads_the_last_pull_request() {
        let output = "opened https://github.com/valentinyeo/token-ladder/pull/66 and \
                      https://github.com/valentinyeo/token-ladder/pull/67 trailing";
        assert_eq!(
            last_pr_url(output).as_deref(),
            Some("https://github.com/valentinyeo/token-ladder/pull/67")
        );
        assert_eq!(last_pr_url("https://github.com/a/b/issues/3"), None);
        assert_eq!(last_pr_url("no link here"), None);
    }

    #[test]
    fn resolve_rung_climbs_only_after_a_work_failure() {
        let mut attempts = Map::new();
        let brief = "Ticket: VSTA-343\nRung: medium\n";
        assert_eq!(
            resolve_rung(brief, &attempts, "ticket:VSTA-343")
                .unwrap()
                .rung,
            Rung::Medium
        );
        attempts.insert(
            "ticket:VSTA-343".to_string(),
            serde_json::json!({"failure": "environment", "rung": "medium"}),
        );
        assert_eq!(
            resolve_rung(brief, &attempts, "ticket:VSTA-343")
                .unwrap()
                .rung,
            Rung::Medium
        );
        attempts.insert(
            "ticket:VSTA-343".to_string(),
            serde_json::json!({"failure": "silent", "rung": "light"}),
        );
        assert_eq!(
            resolve_rung(brief, &attempts, "ticket:VSTA-343")
                .unwrap()
                .rung,
            Rung::Medium
        );
        attempts.insert(
            "ticket:VSTA-343".to_string(),
            serde_json::json!({"failure": "work", "rung": "medium"}),
        );
        let climbed = resolve_rung(brief, &attempts, "ticket:VSTA-343").unwrap();
        assert_eq!(climbed.rung, Rung::Hard);
        assert_eq!(climbed.source, "climb");
        attempts.insert(
            "ticket:VSTA-343".to_string(),
            serde_json::json!({"failure": "work", "rung": "hard"}),
        );
        assert_eq!(
            resolve_rung(brief, &attempts, "ticket:VSTA-343")
                .unwrap()
                .rung,
            Rung::Hard
        );
        let light = "Ticket: VSTA-343\nRung: light\n";
        attempts.insert(
            "ticket:VSTA-343".to_string(),
            serde_json::json!({"failure": "work", "rung": "light"}),
        );
        assert_eq!(
            resolve_rung(light, &attempts, "ticket:VSTA-343")
                .unwrap()
                .rung,
            Rung::Medium
        );
    }

    #[test]
    fn lane_brief_appends_the_author_line_to_a_copy() {
        let dir = std::env::temp_dir().join(format!("token-ladder-runner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let brief = dir.join("brief.txt");
        std::fs::write(&brief, "Ticket: VSTA-343\n").unwrap();
        let (command, copy) = lane_brief(
            "cat brief.txt",
            &brief,
            Some("deepseek/deepseek-v4.1-flash"),
        );
        let copy = copy.unwrap();
        assert!(command.starts_with("export PLAN_PICK_AUTHOR_MODEL=deepseek/deepseek-v4.1-flash; "));
        assert!(command.contains(&copy.display().to_string()));
        let text = std::fs::read_to_string(&copy).unwrap();
        assert!(text.ends_with(
            "Your PR body must contain exactly: Author model: deepseek/deepseek-v4.1-flash\n"
        ));
        drop_brief(&Some(copy.clone()));
        assert!(!copy.exists());
        let (plain, none) = lane_brief("cat brief.txt", &brief, None);
        assert_eq!(plain, "cat brief.txt");
        assert!(none.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mark_limited_and_set_credit_write_atomically() {
        let dir = std::env::temp_dir().join(format!("token-ladder-runner-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let limits_path = dir.join("limits.json");
        let credits_path = dir.join("lane-credits.json");
        std::fs::write(&limits_path, r#"{"codex": 1.0, "opencode:reason": "old"}"#).unwrap();
        std::fs::write(&credits_path, r#"{"vercel": {"usd": 14.24}}"#).unwrap();
        let until = mark_limited(
            &limits_path,
            "opencode",
            1.0,
            1_795_783_606.0,
            "hit a limit",
            "429",
            "error: 429 too many requests",
        )
        .unwrap();
        assert_eq!(until, 1_795_787_206.0);
        let limits: Limits =
            serde_json::from_str(&std::fs::read_to_string(&limits_path).unwrap()).unwrap();
        assert_eq!(limits["opencode"].epoch(), Some(1_795_787_206));
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&limits_path).unwrap()).unwrap();
        assert_eq!(raw["opencode"]["error_line"], "error: 429 too many requests");
        assert_eq!(limits["opencode"].reason().as_deref(), Some("hit a limit"));
        assert!(!limits.contains_key("opencode:reason"));
        assert!(limits.contains_key("codex"));
        assert!(!dir.join("limits.json.tmp").exists());
        set_credit(
            &credits_path,
            "opencode",
            24.64,
            1_795_783_606.0,
            "screenshot",
        )
        .unwrap();
        let credits: Value =
            serde_json::from_str(&std::fs::read_to_string(&credits_path).unwrap()).unwrap();
        assert_eq!(credits["opencode"]["usd"], 24.64);
        assert_eq!(credits["opencode"]["source"], "screenshot");
        assert_eq!(credits["vercel"]["usd"], 14.24);
        assert!(!dir.join("lane-credits.json.tmp").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mark_limited_normalizes_and_truncates_the_detected_error_text() {
        let dir = std::env::temp_dir().join(format!(
            "token-ladder-runner-detected-error-{}",
            std::process::id()
        ));
        let path = dir.join("limits.json");
        let expected = format!(
            "  HTTP 402\n\tPayment   Required  {}\n",
            "é".repeat(SUMMARY_CHARS)
        );
        let output = format!(
            "{}\n{{\"type\":\"turn_start\"}}",
            serde_json::json!({"type": "error", "error": expected})
        );
        let (kind, error_text) = detect_limit(1, &output, false).unwrap();
        mark_limited(
            &path,
            "stub",
            kind.hours(&Config::default()),
            1_795_783_606.0,
            kind.why(),
            kind.source(),
            &error_text,
        )
        .unwrap();
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(error_text, expected);
        let stored = raw["stub"]["error_line"].as_str().unwrap();
        let prefix = "HTTP 402 Payment Required ";
        assert_eq!(
            stored,
            format!("{prefix}{}", "é".repeat(SUMMARY_CHARS - prefix.len()))
        );
        assert_eq!(stored.chars().count(), SUMMARY_CHARS);
        assert!(!stored.contains(['\n', '\r', '\t']));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn until_text_stays_short_on_the_same_day() {
        let now = 1_795_783_606.0;
        assert_eq!(until_text(now + 3600.0, now), "13:46 UTC");
        assert_eq!(until_text(now + 172_800.0, now), "2026-11-29 12:46 UTC");
    }

    #[test]
    fn stamp_or_now_accepts_a_time_without_seconds() {
        let short = stamp_or_now(Some("2026-11-22T22:00Z"), 1.0).unwrap();
        let long = stamp_or_now(Some("2026-11-22T22:00:00Z"), 1.0).unwrap();
        assert_eq!(short, long);
        assert_eq!(stamp_or_now(Some("2026-11-22T23:00:00+01:00"), 1.0).unwrap(), long);
        assert_eq!(stamp_or_now(None, 42.0).unwrap(), 42.0);
        assert!(stamp_or_now(Some("not a date"), 1.0).is_err());
    }

    #[test]
    fn credit_names_lists_every_name_a_credit_flag_can_use() {
        let cfg = Config {
            lanes: vec![LaneSpec {
                lane: "vercel".to_string(),
                pool: None,
                credit: Some("vercel".to_string()),
                command: "run".to_string(),
                ..LaneSpec::default()
            }],
            ..Config::default()
        };
        assert_eq!(credit_names(&cfg), vec!["vercel".to_string()]);
    }
}
