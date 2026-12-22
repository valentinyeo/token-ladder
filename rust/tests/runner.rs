use serde_json::{json, Value};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_token-ladder"))
}

struct Sandbox {
    root: PathBuf,
    home: PathBuf,
    worktree: PathBuf,
    config: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "token-ladder-runner-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let worktree = root.join("worktree");
        std::fs::create_dir_all(home.join(".local/state/token-ladder")).ok();
        std::fs::create_dir_all(&worktree).ok();
        std::fs::write(worktree.join("brief.txt"), "Ticket: VSTA-343\nRung: medium\n").ok();
        Sandbox {
            config: root.join("config.json"),
            root,
            home,
            worktree,
        }
    }

    fn with_config(self, config: Value) -> Self {
        std::fs::write(&self.config, config.to_string()).ok();
        self
    }

    fn state(&self, name: &str) -> PathBuf {
        self.home.join(".local/state/token-ladder").join(name)
    }

    fn write_state(&self, name: &str, text: &str) {
        std::fs::write(self.state(name), text).ok();
    }

    fn state_text(&self, name: &str) -> String {
        std::fs::read_to_string(self.state(name)).unwrap_or_default()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(binary());
        command
            .args(args)
            .current_dir(&self.worktree)
            .env("HOME", &self.home)
            .env("TOKEN_LADDER_CONFIG", &self.config)
            .env("TOKEN_LADDER_ROOT", &self.worktree)
            .env_remove("TOKEN_LADDER_STATE_DIR")
            .env_remove("TOKEN_LADDER_LOCAL_CONFIG")
            .env_remove("PLAN_PICK_LAUNCHES")
            .env_remove("MULTIBOT_SESSION")
            .env_remove("MULTIBOT_SESSION_ID")
            .env_remove("MULTIBOT_BIN")
            .env_remove("PLAN_PICK_WORKER")
            .env_remove("PLAN_PICK_TIMEOUT_SECONDS")
            .env_remove("PLAN_PICK_DEADLINE_UTC")
            .env("PLAN_PICK_NO_SYSTEMD_RUN", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let output = self.command(args).output().expect("binary runs");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).to_string(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    }

    fn run_as_plan_pick(&self, args: &[&str]) -> (i32, String, String) {
        let link = self.root.join("plan-pick");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(binary(), &link).expect("symlink");
        let output = self
            .command(args)
            .arg0(&link)
            .output()
            .expect("binary runs");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).to_string(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    }

    fn launches(&self) -> Vec<Value> {
        self.state_text("launches.jsonl")
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("launch row"))
            .collect()
    }

    fn attempts(&self) -> Value {
        serde_json::from_str(&self.state_text("rung-attempts.json")).unwrap_or_else(|_| json!({}))
    }

    fn limits(&self) -> Value {
        serde_json::from_str(&self.state_text("limits.json")).unwrap_or_else(|_| json!({}))
    }

    fn worktree_text(&self, name: &str) -> String {
        std::fs::read_to_string(self.worktree.join(name)).unwrap_or_default()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn lane(name: &str, command: &str) -> Value {
    json!({"lane": name, "command": command})
}

fn config(lanes: Vec<Value>) -> Value {
    json!({"orchestrator_lane": "antigravity", "lanes": lanes, "limited_hours": 1, "credit_limited_hours": 12})
}

fn now_epoch() -> f64 {
    chrono::Utc::now().timestamp() as f64
}

#[test]
fn run_sets_worker_marker_unsets_multiprompt_tab_and_preserves_path() {
    let sandbox = Sandbox::new("env").with_config(config(vec![lane(
        "stub-a",
        "printf '%s' \"${MULTIPROMPT_TAB-unset}\" > tab.txt; printf '%s' \"$PATH\" > path.txt; \
         printf '%s' \"$PLAN_PICK_WORKER\" > worker.txt; \
         printf '%s' \"${MULTIBOT_SESSION_ID-unset}\" > parent.txt; \
         echo https://github.com/valentinyeo/token-ladder/pull/7",
    )]));
    let output = sandbox
        .command(&["pick", "--run"])
        .env("MULTIPROMPT_TAB", "tab-123")
        .env("MULTIBOT_SESSION", "chat-1")
        .env("MULTIBOT_SESSION_ID", "parent-1")
        .output()
        .expect("binary runs");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(sandbox.worktree_text("tab.txt"), "unset");
    assert_eq!(sandbox.worktree_text("worker.txt"), "1");
    assert_eq!(sandbox.worktree_text("parent.txt"), "unset");
    assert_eq!(sandbox.worktree_text("path.txt"), std::env::var("PATH").expect("PATH"));
    let launches = sandbox.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0]["lane"], "stub-a");
    assert_eq!(launches[0]["rung"], "medium");
    assert_eq!(launches[0]["outcome"], "finished");
    assert_eq!(launches[0]["caller"], "chat-1");
    assert_eq!(
        launches[0]["pr_url"],
        "https://github.com/valentinyeo/token-ladder/pull/7"
    );
    assert!(launches[0]["at"].as_f64().unwrap_or_default() > 0.0);
}

#[test]
fn detached_worker_keeps_parent_tracking_but_not_owner_metadata() {
    let sandbox = Sandbox::new("detached-env").with_config(config(vec![lane(
        "stub-a",
        "printf '%s' \"$MULTIBOT_SESSION_ID\" > parent.txt; \
         printf '%s' \"$MULTIBOT_BIN\" > multibot.txt; \
         printf '%s' \"${MULTIBOT_SESSION-unset}\" > owner.txt; \
         printf '%s' \"$PLAN_PICK_WORKER\" > worker.txt; \
         echo https://github.com/valentinyeo/token-ladder/pull/7",
    )]));
    let output = sandbox.command(&["--plan-pick", "--run"])
        .env("PLAN_PICK_WORKER", "1")
        .env("MULTIBOT_SESSION_ID", "parent-379")
        .env("MULTIBOT_BIN", "/custom/multibotd")
        .env("MULTIBOT_SESSION", "owner")
        .output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(sandbox.worktree_text("parent.txt"), "parent-379");
    assert_eq!(sandbox.worktree_text("multibot.txt"), "/custom/multibotd");
    assert_eq!(sandbox.worktree_text("owner.txt"), "unset");
    assert_eq!(sandbox.worktree_text("worker.txt"), "1");
}

#[test]
fn run_delivers_worker_rules_at_the_start_of_the_brief() {
    let sandbox = Sandbox::new("rules-brief").with_config(config(vec![lane(
        "stub-a", "cat brief.txt; echo https://github.com/valentinyeo/token-ladder/pull/7",
    )]));
    let worker = sandbox.home.join(".gemini/config/plugins/pstack/skills/poteto-mode/worker.md");
    std::fs::create_dir_all(worker.parent().unwrap()).unwrap();
    std::fs::write(&worker, "rules").unwrap();
    for _ in 0..2 {
        let (code, out, err) = sandbox.run_as_plan_pick(&["--run"]);
        assert_eq!(code, 0, "{out}\n{err}");
        let brief = sandbox.worktree_text("brief.txt");
        assert!(brief.starts_with(&format!("Read {} before anything else.\n\n", worker.display())));
        assert_eq!(brief.matches("poteto-mode/worker.md").count(), 1);
        assert!(out.contains(&brief), "{out}");
    }
}

#[test]
fn run_surfaces_time_budget_and_deadline_to_the_lane() {
    let sandbox = Sandbox::new("time-budget").with_config(config(vec![lane(
        "stub-a",
        "printf '%s\\n' \"$PLAN_PICK_TIMEOUT_SECONDS\" \"$PLAN_PICK_DEADLINE_UTC\" > budget-env.txt; \
         cat brief.txt > seen-brief.txt; \
         echo https://github.com/valentinyeo/token-ladder/pull/7",
    )]));
    let output = sandbox.command(&["pick", "--run"])
        .env("PLAN_PICK_TIMEOUT_SECONDS", "1200")
        .env("PLAN_PICK_DEADLINE_UTC", "2026-11-24T12:00:00Z")
        .output()
        .expect("binary runs");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        sandbox.worktree_text("budget-env.txt"),
        "1200\n2026-11-24T12:00:00Z\n"
    );
    let brief = sandbox.worktree_text("seen-brief.txt");
    let line = "Time budget: 20m (1200s, hard timeout at 2026-11-24T12:00:00Z). Pace your work and commit/verify before the deadline.";
    assert!(brief.contains(line), "{brief}");
    assert_eq!(brief.matches("Time budget:").count(), 1, "{brief}");
}

#[test]
fn detached_cli_reports_submission_and_systemd_failure() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new("detached-cli");
    let bin = sandbox.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let systemd = bin.join("systemd-run");
    std::fs::write(&systemd, "#!/bin/sh\nprintf '%s\\n' \"$@\" > systemd-args.txt\necho submission-error >&2\nexit \"${SYSTEMD_EXIT:-0}\"\n").unwrap();
    std::fs::set_permissions(&systemd, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    for surface in ["pick", "--plan-pick"] {
        let output = sandbox.command(&[surface, "--detached", "--ticket", "VSTA-379", "--json"])
            .env("PATH", &path).env("MULTIBOT_SESSION_ID", "parent-379")
            .env_remove("SYSTEMD_EXIT").output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(status["unit"].as_str().unwrap().starts_with("plan-pick-VSTA-379-"));
        assert!(status["log"].as_str().unwrap().ends_with(".log"));
        let sent = sandbox.worktree_text("systemd-args.txt");
        assert!(sent.contains("--setenv=MULTIBOT_SESSION_ID=parent-379\n"));
        assert!(sent.contains("--setenv=PLAN_PICK_WORKER=1\n"));
        assert!(!sent.lines().any(|line| line == "--detached"));
        assert!(sandbox.launches().is_empty());
    }
    let failed = sandbox.command(&["--plan-pick", "--detached"])
        .env("PATH", &path).env("SYSTEMD_EXIT", "1").output().unwrap();
    assert_eq!(failed.status.code(), Some(1));
    assert!(failed.stdout.is_empty());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("submission-error"));
}

#[test]
fn run_marks_a_quota_lane_limited_and_retries_the_next_lane() {
    let sandbox = Sandbox::new("quota").with_config(config(vec![
        lane("stub-a", "echo '429 rate limit exceeded'; exit 1"),
        lane(
            "stub-b",
            "echo https://github.com/valentinyeo/token-ladder/pull/99",
        ),
    ]));
    let (code, out, err) = sandbox.run(&["pick", "--run"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("plan-pick: lane stub-b finished after"),
        "missing summary line: {out}"
    );
    assert!(out.contains("pull/99"), "{out}");
    assert!(
        err.contains("lane stub-a hit a rate or usage limit"),
        "missing limit line: {err}"
    );
    let limits = sandbox.limits();
    let until = limits["stub-a"]["until"].as_f64().unwrap_or_default();
    assert!(until > now_epoch() + 1800.0);
    assert_eq!(limits["stub-a"]["reason"], "hit a rate or usage limit");
    assert_eq!(limits["stub-a"]["source"], "429");
    assert!(limits["stub-a"]["error_line"]
        .as_str()
        .unwrap_or_default()
        .contains("429"));
    let launches = sandbox.launches();
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[0]["lane"], "stub-a");
    assert_eq!(launches[0]["outcome"], "limited");
    assert_eq!(launches[1]["lane"], "stub-b");
    assert_eq!(launches[1]["outcome"], "finished");
    assert_eq!(
        launches[1]["pr_url"],
        "https://github.com/valentinyeo/token-ladder/pull/99"
    );
    assert_eq!(sandbox.attempts()["ticket:VSTA-343"]["failure"], Value::Null);
}

#[test]
fn plan_pick_run_cancelled_worker_does_not_fall_back_or_record_a_work_failure() {
    for (name, command) in [
        ("empty", "exit 130"),
        ("rate", "echo '429 rate limit exceeded'; exit 130"),
        ("credit", "echo '402 payment required'; exit 130"),
        (
            "environment",
            "echo 'BLOCKED by heavy-local-guard: tests must run in CI'; exit 130",
        ),
        ("sigint", "kill -s INT $$"),
    ] {
        let sandbox = Sandbox::new(&format!("cancelled-{name}")).with_config(config(vec![
            lane("stub-a", command),
            lane("stub-b", "echo fallback > fallback.txt; echo launched"),
        ]));
        let mut run = sandbox.command(&["--run"]);
        run.arg0("plan-pick");
        if name == "sigint" {
            let bin = sandbox.root.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::os::unix::fs::symlink("/bin/bash", bin.join("bash")).unwrap();
            run.env("PATH", &bin);
        }
        let output = run.output().expect("binary runs");
        assert_eq!(output.status.code(), Some(130), "{name}: {output:?}");
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(!err.contains("trying the next lane"), "{name}: {err}");
        assert!(!sandbox.worktree.join("fallback.txt").exists(), "{name}");
        let launches = sandbox.launches();
        assert_eq!(launches.len(), 1, "{name}: {launches:?}");
        assert_eq!(launches[0]["lane"], "stub-a");
        assert_eq!(launches[0]["outcome"], "cancelled");
        assert_eq!(launches[0]["exit_code"], 130);
        assert!(sandbox.limits().get("stub-a").is_none(), "{name}");
        let attempts = sandbox.attempts();
        assert_eq!(attempts["ticket:VSTA-343"]["failure"], "cancelled");
        assert_eq!(attempts["ticket:VSTA-343"]["exit_code"], 130);
        assert_eq!(attempts["ticket:VSTA-343"]["rung"], "medium");
    }
}

#[test]
fn run_marks_empty_credit_limited_with_the_credit_hours() {
    let sandbox = Sandbox::new("credit-limit").with_config(config(vec![
        lane("stub-a", "echo '402 payment required'; exit 1"),
        lane("stub-b", "echo nothing to see"),
    ]));
    let (_code, _out, err) = sandbox.run(&["pick", "--run"]);
    assert!(err.contains("lane stub-a is out of credit"), "{err}");
    let limits = sandbox.limits();
    let until = limits["stub-a"]["until"].as_f64().unwrap_or_default();
    assert!(until > now_epoch() + 11.5 * 3600.0, "{until}");
    assert_eq!(limits["stub-a"]["source"], "quota error");
}

#[test]
fn run_records_an_environment_refusal_without_climbing() {
    let sandbox = Sandbox::new("environment").with_config(config(vec![lane(
        "stub-a",
        "echo 'BLOCKED by heavy-local-guard: tests must run in CI'; exit 3",
    )]));
    let (code, _out, err) = sandbox.run(&["pick", "--run"]);
    assert_ne!(code, 0);
    assert!(err.contains("environment refusal"), "{err}");
    assert!(err.contains("no rung climb"), "{err}");
    let attempts = sandbox.attempts();
    assert_eq!(attempts["ticket:VSTA-343"]["failure"], "environment");
    assert_eq!(attempts["ticket:VSTA-343"]["rung"], "medium");
    assert_eq!(attempts["ticket:VSTA-343"]["exit_code"], 3);
    assert!(sandbox.limits().get("stub-a").is_none());
    assert_eq!(sandbox.launches()[0]["outcome"], "environment");
}

#[test]
fn run_records_a_work_failure_so_the_next_pick_climbs_a_rung() {
    let sandbox = Sandbox::new("climb").with_config(config(vec![
        lane("stub-a", "echo 'error: the tests failed'; exit 1"),
        lane(
            "codex",
            "echo https://github.com/valentinyeo/token-ladder/pull/100",
        ),
    ]));
    let (code, out, _err) = sandbox.run(&["pick", "--run"]);
    assert_eq!(code, 1);
    assert!(out.contains("with no pull request"), "{out}");
    let attempts = sandbox.attempts();
    assert_eq!(attempts["ticket:VSTA-343"]["failure"], "work");
    assert_eq!(attempts["ticket:VSTA-343"]["rung"], "medium");
    let (code, _out, err) = sandbox.run(&["pick", "--run"]);
    assert_eq!(code, 0, "{err}");
    let launches = sandbox.launches();
    let climbed = launches.last().expect("climbed launch");
    assert_eq!(climbed["rung"], "hard");
    assert_eq!(climbed["rung_source"], "climb");
    assert_eq!(climbed["lane"], "codex");
    assert_eq!(climbed["outcome"], "finished");
    assert_eq!(sandbox.attempts()["ticket:VSTA-343"]["rung"], "hard");
}

#[test]
fn run_writes_a_null_lane_row_and_exits_75_when_no_lane_is_free() {
    let sandbox = Sandbox::new("empty").with_config(config(vec![]));
    let (code, _out, err) = sandbox.run(&["pick", "--run"]);
    assert_eq!(code, 75, "{err}");
    assert!(err.contains("no lane left"), "{err}");
    let launches = sandbox.launches();
    assert_eq!(launches.len(), 1);
    assert!(launches[0]["lane"].is_null());
    assert_eq!(launches[0]["outcome"], "none");
    assert_eq!(launches[0]["rung"], "medium");
}

#[test]
fn run_refuses_a_brief_flag_and_reads_brief_txt_from_the_worktree() {
    let sandbox = Sandbox::new("brief").with_config(config(vec![lane("stub-a", "cat brief.txt")]));
    let (code, _out, err) = sandbox.run(&["pick", "--run", "--brief", "other.txt"]);
    assert_eq!(code, 2);
    assert!(err.contains("--run reads brief.txt"), "{err}");
    assert!(sandbox.launches().is_empty());
    let (code, out, err) = sandbox.run(&["pick", "--run"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Ticket: VSTA-343"), "{out}");
}

#[test]
fn run_appends_the_author_model_line_to_the_worker_brief() {
    let sandbox = Sandbox::new("author").with_config(config(vec![lane(
        "stub-a",
        "true --model deepseek-v4.1-flash; echo model=$PLAN_PICK_AUTHOR_MODEL; cat brief.txt; \
         echo https://github.com/valentinyeo/token-ladder/pull/101",
    )]));
    let (code, out, err) = sandbox.run(&["pick", "--run"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("model=deepseek/deepseek-v4.1-flash"), "{out}");
    assert!(
        out.contains(
            "Your PR body must contain exactly: Author model: deepseek/deepseek-v4.1-flash"
        ),
        "{out}"
    );
    assert!(!out.contains("gets no Author model line"), "{err}");
}

fn pinned_config(codex_command: &str) -> Value {
    config(vec![
        lane("commandcode", "echo commandcode >> ran.txt; echo launched"),
        lane("vercel", "echo vercel >> ran.txt; echo launched"),
        json!({"lane": "codex", "pool": "codex", "command": codex_command}),
    ])
}

#[test]
fn plan_pick_run_hard_flag_launches_only_heavy_without_a_brief_rung() {
    let sandbox = Sandbox::new("hard-flag")
        .with_config(pinned_config("echo codex >> ran.txt; echo launched"));
    std::fs::write(sandbox.worktree.join("brief.txt"), "Ticket: VSTA-351\n").unwrap();
    sandbox.write_state(
        "status.json",
        r#"{"pools":{"codex":{"state":"ON","pace_ratio":0.5}}}"#,
    );
    let (code, _out, err) = sandbox.run_as_plan_pick(&["--run", "--rung", "hard"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(sandbox.worktree_text("ran.txt"), "codex\n");
    let launches = sandbox.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0]["lane"], "codex");
    assert_eq!(launches[0]["rung"], "hard");
    assert_eq!(launches[0]["rung_source"], "flag");
}

#[test]
fn plan_pick_run_hard_refuses_instead_of_running_a_workhorse() {
    let sandbox = Sandbox::new("hard-unavailable")
        .with_config(pinned_config("echo codex >> ran.txt; echo launched"));
    sandbox.write_state("status.json", r#"{"pools":{"codex":{"state":"OFF"}}}"#);
    let (code, _out, err) = sandbox.run_as_plan_pick(&["--run", "--rung", "hard"]);
    assert_eq!(code, 75, "{err}");
    assert!(sandbox.worktree_text("ran.txt").is_empty());
    let launches = sandbox.launches();
    assert_eq!(launches.len(), 1);
    assert!(launches[0]["lane"].is_null());
    assert_eq!(launches[0]["rung"], "hard");
}

#[test]
fn plan_pick_run_lane_flag_and_brief_pin_launch_only_codex_despite_pace() {
    for source in ["flag", "brief"] {
        let sandbox = Sandbox::new(&format!("pin-{source}"))
            .with_config(pinned_config("echo codex >> ran.txt; echo launched"));
        sandbox.write_state(
            "status.json",
            r#"{"pools":{"codex":{"state":"ON","pace_ratio":1.5}}}"#,
        );
        let args = if source == "flag" {
            vec!["--run", "--lane", "codex"]
        } else {
            std::fs::write(
                sandbox.worktree.join("brief.txt"),
                "Ticket: VSTA-351\nLane: codex\n",
            )
            .unwrap();
            vec!["--run"]
        };
        let (code, _out, err) = sandbox.run_as_plan_pick(&args);
        assert_eq!(code, 0, "{source}: {err}");
        assert_eq!(sandbox.worktree_text("ran.txt"), "codex\n");
        assert_eq!(sandbox.launches()[0]["lane"], "codex");
    }
}

#[test]
fn plan_pick_run_pinned_codex_refuses_off_limited_and_quota_without_fallback() {
    for source in ["flag", "brief"] {
        for unavailable in ["off", "limited", "429", "quota", "silent"] {
            let command = match unavailable {
                "429" => "echo codex >> ran.txt; echo '429 rate limit exceeded'; exit 1",
                "quota" => "echo codex >> ran.txt; echo '402 payment required'; exit 1",
                "silent" => "echo codex >> ran.txt",
                _ => "echo codex >> ran.txt; echo launched",
            };
            let sandbox = Sandbox::new(&format!("pin-{source}-{unavailable}"))
                .with_config(pinned_config(command));
            let state = if unavailable == "off" { "OFF" } else { "ON" };
            sandbox.write_state(
                "status.json",
                &json!({"pools":{"codex":{"state":state}}}).to_string(),
            );
            if unavailable == "limited" {
                sandbox.write_state(
                    "limits.json",
                    &json!({"codex":now_epoch() + 3600.0}).to_string(),
                );
            }
            let args = if source == "flag" {
                vec!["--run", "--lane", "codex"]
            } else {
                std::fs::write(
                    sandbox.worktree.join("brief.txt"),
                    "Ticket: VSTA-351\nLane: codex\n",
                )
                .unwrap();
                vec!["--run"]
            };
            let (code, _out, err) = sandbox.run_as_plan_pick(&args);
            assert_eq!(code, 75, "{source} {unavailable}: {err}");
            let attempted = matches!(unavailable, "429" | "quota" | "silent");
            assert_eq!(
                sandbox.worktree_text("ran.txt"),
                if attempted { "codex\n" } else { "" }
            );
            let launches = sandbox.launches();
            assert_eq!(launches.len(), if attempted { 2 } else { 1 });
            let last = launches.last().expect("null launch");
            assert!(last["lane"].is_null());
            assert_eq!(last["outcome"], "none");
            if attempted {
                assert_eq!(launches[0]["lane"], "codex");
                assert_eq!(launches[0]["outcome"], "limited");
                assert!(sandbox.limits()["codex"]["until"].as_f64().unwrap() > now_epoch());
                assert!(!err.contains("trying the next lane"), "{err}");
            }
        }
    }
}

#[test]
fn plan_pick_run_claude_and_anthropic_pins_apply_medium_overrides() {
    use std::os::unix::fs::PermissionsExt;

    let repo_config: Value = serde_json::from_str(include_str!("../../config.json")).unwrap();
    for name in ["claude", "anthropic"] {
        for state in ["ON", "OFF"] {
            let sandbox =
                Sandbox::new(&format!("pin-{name}-{state}")).with_config(repo_config.clone());
            let bin = sandbox.home.join(".local/bin");
            std::fs::create_dir_all(&bin).unwrap();
            let stub = bin.join("claude");
            std::fs::write(
                &stub,
                "#!/bin/sh\nprintf '%s\n' \"$@\" > args.txt\nprintf '%s' \"$PLAN_PICK_AUTHOR_MODEL\" > author.txt\necho https://github.com/valentinyeo/token-ladder/pull/7\n",
            ).unwrap();
            std::fs::set_permissions(stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            sandbox.write_state(
                "status.json",
                &json!({
                    "pools": {"claude": {"state": state, "pace_ratio": 0.3}}
                })
                .to_string(),
            );
            let (code, _out, err) = sandbox.run_as_plan_pick(&["--run", "--lane", name]);
            if state == "ON" {
                assert_eq!(code, 0, "{name}: {err}");
                assert_eq!(sandbox.launches()[0]["lane"], "claude");
                assert_eq!(
                    sandbox.worktree_text("author.txt"),
                    "anthropic/claude-sonnet-5-5"
                );
                let args = sandbox.worktree_text("args.txt");
                assert!(
                    args.contains("--model\nclaude-sonnet-5-5\n--effort\nmedium\n"),
                    "{args}"
                );
                assert!(
                    args.contains("--output-format\nstream-json\n--verbose\n"),
                    "{args}"
                );
                assert!(args.contains("Ticket: VSTA-343"), "{args}");
                assert!(
                    args.contains("Author model: anthropic/claude-sonnet-5-5"),
                    "{args}"
                );
            } else {
                assert_eq!(code, 75, "{name}: {err}");
                assert!(err.contains("pool OFF"), "{err}");
                assert!(sandbox.worktree_text("args.txt").is_empty());
                assert!(sandbox.launches().last().unwrap()["lane"].is_null());
            }
        }
    }
}

#[test]
fn plan_pick_run_pinned_orchestrators_are_refused_as_chat_only() {
    let sandbox = Sandbox::new("pin-chat-only").with_config(config(vec![
        lane("commandcode", "echo commandcode >> ran.txt"),
        lane("antigravity", "echo antigravity >> ran.txt"),
        json!({"lane": "claude", "chat_only": true, "command": "echo claude >> ran.txt"}),
    ]));
    for name in ["antigravity", "claude"] {
        let (code, _out, err) = sandbox.run_as_plan_pick(&["--run", "--lane", name]);
        assert_eq!(code, 75, "{err}");
        assert!(err.contains("chat-only pool, never workers"), "{err}");
        assert!(sandbox.worktree_text("ran.txt").is_empty());
        assert!(sandbox.launches().last().expect("null launch")["lane"].is_null());
    }
}

#[test]
fn plan_pick_limited_writes_limits_json_atomically() {
    let sandbox = Sandbox::new("limited").with_config(config(vec![lane("stub-a", "true")]));
    sandbox.write_state("limits.json", r#"{"codex": 1.0}"#);
    let (code, out, err) = sandbox.run_as_plan_pick(&[
        "--limited",
        "stub-a",
        "--hours",
        "4",
        "--reason",
        "dashboard says 100% used",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Lane stub-a is skipped until"), "{out}");
    let limits = sandbox.limits();
    let now = now_epoch();
    let until = limits["stub-a"]["until"].as_f64().unwrap_or_default();
    assert!(until > now + 3.9 * 3600.0 && until < now + 4.1 * 3600.0);
    assert_eq!(limits["stub-a"]["reason"], "dashboard says 100% used");
    assert_eq!(limits["stub-a"]["source"], "manual");
    assert_eq!(limits["codex"], 1.0);
    assert!(!sandbox.state("limits.json.tmp").exists());
}

#[test]
fn plan_pick_limited_refuses_an_unknown_lane() {
    let sandbox = Sandbox::new("limited-unknown").with_config(config(vec![lane("stub-a", "true")]));
    let (code, _out, err) = sandbox.run_as_plan_pick(&["--limited", "nope"]);
    assert_eq!(code, 2);
    assert!(err.contains("unknown lane nope"), "{err}");
    assert!(err.contains("stub-a"), "{err}");
}

#[test]
fn plan_pick_set_credit_writes_lane_credits_json_atomically() {
    let sandbox = Sandbox::new("credit").with_config(json!({
        "lanes": [{"lane": "opencode", "pool": "opencode", "command": "true"}],
        "limited_hours": 1
    }));
    sandbox.write_state("lane-credits.json", r#"{"vercel": {"usd": 14.24}}"#);
    let (code, out, err) = sandbox.run_as_plan_pick(&[
        "--set-credit",
        "opencode",
        "24.64",
        "--credit-source",
        "console screenshot",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Stored opencode balance anchor at"), "{out}");
    assert!(out.contains("console screenshot"), "{out}");
    let credits: Value =
        serde_json::from_str(&sandbox.state_text("lane-credits.json")).expect("credits json");
    assert_eq!(credits["opencode"]["usd"], 24.64);
    assert_eq!(credits["opencode"]["source"], "console screenshot");
    assert_eq!(credits["vercel"]["usd"], 14.24);
    assert!(!sandbox.state("lane-credits.json.tmp").exists());
}

#[test]
fn plan_pick_set_credit_refuses_a_noncredit_lane_and_a_future_anchor() {
    let sandbox = Sandbox::new("credit-bad").with_config(json!({
        "lanes": [{"lane": "opencode", "pool": "opencode", "command": "true"}],
        "limited_hours": 1
    }));
    let (code, _out, err) = sandbox.run_as_plan_pick(&["--set-credit", "codex", "5"]);
    assert_eq!(code, 2);
    assert!(err.contains("--set-credit needs a credit lane"), "{err}");
    let (code, _out, err) = sandbox.run_as_plan_pick(&["--set-credit", "opencode", "not-a-number"]);
    assert_eq!(code, 2);
    assert!(err.contains("needs a number of USD"), "{err}");
    assert!(sandbox.state_text("lane-credits.json").is_empty());
}

#[test]
fn plans_json_keeps_chat_only_when_the_plan_or_its_pool_says_so() {
    let sandbox = Sandbox::new("plans").with_config(json!({
        "lanes": [{"lane": "stub-a", "command": "true"}],
        "plans": [
            {"name": "Google plan", "vendor": "google", "pool": "google", "chat_only": true},
            {"name": "Codex plan", "vendor": "openai", "pool": "codex"},
            {"name": "Plain plan", "vendor": "zai", "pool": "grok"}
        ],
        "limited_hours": 1
    }));
    sandbox.write_state(
        "status.json",
        r#"{"ts": 1795785009.0, "pools": {"google": {"state": "ON", "used_pct": 40.0},
             "codex": {"state": "ON", "used_pct": 20.0, "chat_only": true},
             "grok": {"state": "ON", "used_pct": 10.0}}}"#,
    );
    sandbox.write_state("lane-credits.json", "{}");
    sandbox.write_state("limits.json", "{}");
    let (code, out, err) = sandbox.run_as_plan_pick(&["--plans", "--json"]);
    assert_eq!(code, 0, "{err}");
    let value: Value = serde_json::from_str(&out).expect("plans json");
    let rows = value["plans"].as_array().expect("plan rows");
    let chat_only = |name: &str| {
        rows.iter()
            .find(|row| row["name"] == name)
            .map(|row| row["chat_only"].as_bool().unwrap_or(false))
            .expect("plan row")
    };
    assert!(chat_only("Google plan"));
    assert!(chat_only("Codex plan"));
    assert!(!chat_only("Plain plan"));
}

#[test]
fn pools_json_reads_a_pools_wrapper_without_a_timestamp() {
    let sandbox = Sandbox::new("pools-wrapper").with_config(config(vec![lane("stub-a", "true")]));
    sandbox.write_state(
        "status.json",
        r#"{"pools": {"codex": {"state": "ON", "used_pct": 56.0}}}"#,
    );
    sandbox.write_state("lane-credits.json", "{}");
    sandbox.write_state("limits.json", "{}");
    let (code, out, err) = sandbox.run(&["pools", "--json"]);
    assert_eq!(code, 0, "{err}");
    let value: Value = serde_json::from_str(&out).expect("pools json");
    assert_eq!(value["codex"]["state"], "ON");
    assert_eq!(value["codex"]["used_pct"], 56.0);
    assert!(value.get("pools").is_none());
}

#[test]
fn workers_use_capped_scopes_or_fall_back_without_changing_path() {
    use std::os::unix::fs::PermissionsExt;
    for (mode, has_timeout) in [
        ("available", true),
        ("no-bus", true),
        ("no-version", true),
        ("disabled", true),
        ("missing", true),
        ("available", false),
        ("no-bus", false),
        ("no-version", false),
        ("disabled", false),
        ("missing", false),
    ] {
        let sandbox =
            Sandbox::new(&format!("scope-{mode}-{has_timeout}")).with_config(config(vec![lane(
                "stub-a",
                "echo ran >> runs.txt; echo https://github.com/valentinyeo/token-ladder/pull/7",
            )]));
        let bin = sandbox.root.join("bin");
        std::fs::create_dir_all(&bin).expect("bin directory");
        std::os::unix::fs::symlink("/bin/bash", bin.join("bash")).expect("bash on PATH");
        if has_timeout {
            let path = bin.join("timeout");
            std::fs::write(
                &path,
                "#!/bin/bash\nprintf '%s\\n' \"$*\" >> timeout-calls.txt\nshift 2\nexec \"$@\"\n",
            )
            .expect("timeout stub");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .expect("executable timeout stub");
        }
        if mode != "missing" {
            let script = format!(
                "#!/bin/bash\nprintf '%s\\n' \"$*\" >> scope-calls.txt\nif [[ $* == *RuntimeMaxSec* ]]; then exit 1; fi\nif [[ $2 == --version ]]; then {} ; fi\nif [[ ${{!#}} == true ]]; then {} ; fi\nwhile [[ $1 != -- ]]; do shift; done\nshift\nexec \"$@\"\n",
                if mode == "no-version" { "exit 1" } else { "exit 0" },
                if mode == "no-bus" { "exit 1" } else { "exit 0" },
            );
            let path = bin.join("systemd-run");
            std::fs::write(&path, script).expect("systemd stub");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .expect("executable stub");
        }
        let mut command = sandbox.command(&["pick", "--run"]);
        command.env("PATH", &bin);
        if mode != "disabled" {
            command.env_remove("PLAN_PICK_NO_SYSTEMD_RUN");
        }
        let output = command.output().expect("run");
        assert!(
            output.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(sandbox.worktree_text("runs.txt"), "ran\n", "{mode}");
        let timeout_calls = sandbox.worktree_text("timeout-calls.txt");
        if has_timeout {
            assert!(
                timeout_calls.starts_with("--kill-after=30 2700 bash -c "),
                "{mode}: {timeout_calls}"
            );
            assert_eq!(timeout_calls.lines().count(), 1, "{mode}: {timeout_calls}");
        } else {
            assert!(timeout_calls.is_empty(), "{mode}: {timeout_calls}");
        }
        let calls = sandbox.worktree_text("scope-calls.txt");
        assert!(!calls.contains("RuntimeMaxSec"), "{mode}: {calls}");
        if mode == "available" {
            assert!(calls.contains("--user --scope -p CPUQuota=200% -p MemoryMax=4G -- bash -c"), "{calls}");
            assert_eq!(calls.lines().count(), 3);
        } else {
            assert!(!calls.contains("-- bash"), "{mode}: {calls}");
            if mode == "disabled" || mode == "missing" {
                assert!(calls.is_empty(), "{mode}: {calls}");
            }
        }
    }
}
