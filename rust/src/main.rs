#![deny(clippy::all, clippy::unwrap_used, clippy::expect_used)]

use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use token_ladder::collect;
use token_ladder::config::{
    iso_stamp, trim_float, Config, Credits, LaneSpec, Limits, Pool, Pools, State, StatePaths,
};
use token_ladder::ledger;
use token_ladder::usage;
use token_ladder::domain::{LanePin, PickResult, Rung, RungContext};
use token_ladder::hooks;
use token_ladder::picker::{self, LaneContext, PickContext};
use token_ladder::runner::{self, RunRequest};

const ALLOWED_EXIT: u8 = 0;
const REFUSED_EXIT: u8 = 3;
const FAILED_EXIT: u8 = 1;
const USAGE_EXIT: u8 = 2;

#[derive(Parser, Debug)]
#[command(
    name = "token-ladder",
    version,
    about = "Token Ladder: pool state, tier-first lane picker and fast hooks"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
enum Command {
    Status,
    Collect,
    Mode(ModeArgs),
    Route(RouteArgs),
    GrokSet(GrokSetArgs),
    Pools(PoolsArgs),
    Pick(PickArgs),
    ResetAdd(ResetAddArgs),
    HookBash,
    HookPrompt,
    HookAgent,
}

#[derive(Args, Debug)]
struct ModeArgs {
    #[arg(value_name = "claude|codex|auto")]
    mode: String,
}

#[derive(Args, Debug)]
struct RouteArgs {
    #[arg(long, value_name = "OWNER/NAME")]
    repo: String,
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
struct GrokSetArgs {
    #[arg(value_name = "USED_PCT")]
    used_pct: Option<f64>,
    #[arg(long, value_name = "USED_PCT")]
    pct: Option<f64>,
    #[arg(long = "reset", value_name = "ISO8601")]
    reset: Option<String>,
    #[arg(long = "resets-at", value_name = "ISO8601")]
    resets_at: Option<String>,
}

#[derive(Args, Debug)]
struct ResetAddArgs {
    #[arg(value_name = "codex|claude")]
    plan: String,
    #[arg(value_name = "EXPIRES_ISO8601")]
    expires: String,
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct PoolsArgs {
    #[arg(long)]
    json: bool,
    #[arg(long, value_name = "FILE")]
    pools: Option<PathBuf>,
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct PickArgs {
    #[arg(long)]
    json: bool,
    #[arg(long, value_name = "PATH", default_value = "brief.txt")]
    brief: PathBuf,
    #[arg(long, value_name = "light|medium|hard")]
    rung: Option<String>,
    #[arg(long, value_name = "LANE")]
    lane: Option<String>,
    #[arg(long = "plans")]
    plans: bool,
    #[arg(long = "lane-ok", value_name = "LANE_OR_VENDOR")]
    lane_ok: Option<String>,
    #[arg(long = "cloud")]
    cloud: bool,
    #[arg(long = "not-vendor", value_name = "VENDOR")]
    not_vendor: Vec<String>,
    #[arg(long = "loop-interval")]
    loop_interval: bool,
    #[arg(long = "claude-helper")]
    claude_helper: bool,
    #[arg(long = "run")]
    run: bool,
    #[arg(long, conflicts_with_all = [
        "plans", "lane_ok", "cloud", "loop_interval", "claude_helper", "limited",
        "set_credit", "read_credits", "opencode_usage_export", "burn", "pace_log",
    ])]
    detached: bool,
    #[arg(long, requires = "detached", value_name = "NAME")]
    unit: Option<String>,
    #[arg(long, requires = "detached", value_name = "PATH")]
    log: Option<PathBuf>,
    #[arg(long, requires = "detached", value_name = "SECS")]
    timeout: Option<u64>,
    #[arg(long, requires = "detached", value_name = "KEY")]
    ticket: Option<String>,
    #[arg(long, requires = "detached", value_name = "ID")]
    notify_session: Option<String>,
    #[arg(long, value_name = "LANE")]
    limited: Option<String>,
    #[arg(long, value_name = "LANE_USD", num_args = 2)]
    set_credit: Option<Vec<String>>,
    #[arg(long = "credit-at", value_name = "ISO8601")]
    credit_at: Option<String>,
    #[arg(long = "credit-source", value_name = "TEXT")]
    credit_source: Option<String>,
    #[arg(long, value_name = "N")]
    hours: Option<f64>,
    #[arg(long, value_name = "TEXT")]
    reason: Option<String>,
    #[arg(long, value_name = "FILE")]
    pools: Option<PathBuf>,
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    #[arg(long = "read-credits", value_name = "LANE", num_args = 0..)]
    read_credits: Option<Vec<String>>,
    #[arg(long = "opencode-usage-export")]
    opencode_usage_export: bool,
    #[arg(long)]
    burn: bool,
    #[arg(long = "pace-log", value_name = "FILE", num_args = 0..=1, default_missing_value = "")]
    pace_log: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    name = "plan-pick",
    version,
    about = "Pick the lane for the next background worker"
)]
struct PlanPickCli {
    #[command(flatten)]
    args: PickArgs,
}

#[derive(Serialize)]
struct PoolsReport {
    claude: PoolReport,
    codex: PoolReport,
    grok: PoolReport,
    google: PoolReport,
}

#[derive(Serialize)]
struct PoolReport {
    state: String,
    used_pct: Option<f64>,
    pace_ratio: Option<f64>,
    resets_at: Option<i64>,
    hours_left: Option<f64>,
    window_minutes: Option<u64>,
    chat_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

impl PoolReport {
    fn from(pool: Option<&Pool>, chat_only: bool) -> Self {
        match pool {
            Some(pool) => PoolReport {
                state: pool.state_label(),
                used_pct: pool.used_pct,
                pace_ratio: pool.pace_ratio,
                resets_at: pool.reset_epoch(),
                hours_left: pool.hours_left,
                window_minutes: pool.window_minutes,
                chat_only: pool.chat_only || chat_only,
                note: pool.note.clone(),
            },
            None => PoolReport {
                state: "unknown".to_string(),
                used_pct: None,
                pace_ratio: None,
                resets_at: None,
                hours_left: None,
                window_minutes: None,
                chat_only,
                note: Some("no reading".to_string()),
            },
        }
    }

    fn line(&self, name: &str) -> String {
        let used = match self.used_pct {
            Some(used) => format!("{used:.0}%"),
            None => "?".to_string(),
        };
        let reset = match self.resets_at {
            Some(epoch) => iso_stamp(epoch),
            None => "unknown".to_string(),
        };
        let mut state = self.state.clone();
        if self.chat_only {
            state.push_str(" (chat-only)");
        }
        match self.note.as_deref().filter(|note| !note.is_empty()) {
            Some(note) => format!("{name}: {used} used, reset {reset}, {state} ({note})"),
            None => format!("{name}: {used} used, reset {reset}, {state}"),
        }
    }
}

fn state_paths() -> StatePaths {
    match std::env::var_os("TOKEN_LADDER_STATE_DIR") {
        Some(dir) => StatePaths::under(PathBuf::from(dir)),
        None => StatePaths::default(),
    }
}

fn load_config(path: Option<&Path>) -> Result<Config, String> {
    let path = match path {
        Some(path) => path.to_path_buf(),
        None => token_ladder::config::config_path(),
    };
    let local = match path {
        _ if std::env::var_os("TOKEN_LADDER_LOCAL_CONFIG").is_some() => {
            token_ladder::config::local_config_path()
        }
        _ => {
            let beside = path.with_file_name("config.local.json");
            if beside.is_file() {
                Some(beside)
            } else {
                None
            }
        }
    };
    Config::load_with_local(&path, local.as_deref()).map_err(|error| error.to_string())
}

fn load_pools(path: Option<&Path>, state: &State, config: &Config) -> Result<Pools, String> {
    match path {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("cannot read pools from {}: {error}", path.display()))?;
            parse_pools(&text)
        }
        None => Ok(with_credit_pools(state.pools().clone(), state, config)),
    }
}

fn parse_pools(text: &str) -> Result<Pools, String> {
    let value: Value = serde_json::from_str(text).map_err(|error| format!("bad pool JSON: {error}"))?;
    if let Some(wrapper) = value.as_object().and_then(|object| object.get("pools")) {
        return serde_json::from_value::<Pools>(wrapper.clone())
            .map_err(|error| format!("bad pool JSON: {error}"));
    }
    serde_json::from_value::<Pools>(value).map_err(|error| format!("bad pool JSON: {error}"))
}

fn with_credit_pools(mut pools: Pools, state: &State, config: &Config) -> Pools {
    for (name, entry) in &state.credits {
        let key = format!("credit:{name}");
        if pools.contains_key(&key) {
            continue;
        }
        if let Some(pool) = credit_pool(entry, config) {
            pools.insert(key, pool);
        }
    }
    pools
}

fn credit_pool(entry: &token_ladder::config::CreditEntry, config: &Config) -> Option<Pool> {
    let remaining = entry.remaining_usd()?;
    let floor = config.credit_floor_usd;
    let state = if remaining < floor { "OFF" } else { "ON" };
    let mut pool = Pool {
        state: Some(state.to_string()),
        credits_usd: Some(remaining),
        credit_floor_usd: Some(floor),
        note: Some(format!("${remaining:.2} credit left")),
        resets_at: entry.resets_at.clone(),
        ..Pool::default()
    };
    if let Some(limit) = entry.limit_usd.filter(|limit| *limit > 0.0) {
        pool.used_pct = Some(((limit - remaining) / limit * 100.0).clamp(0.0, 100.0));
    }
    Some(pool)
}

fn now_epoch() -> i64 {
    chrono::Utc::now().timestamp()
}

fn read_stdin() -> String {
    let mut buffer = String::new();
    match std::io::stdin().read_to_string(&mut buffer) {
        Ok(_) => buffer,
        Err(_) => String::new(),
    }
}

fn parse_json(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

fn deny(reason: &str) -> ExitCode {
    let payload = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason
        }
    });
    println!("{payload}");
    ExitCode::from(ALLOWED_EXIT)
}

fn hook_bash() -> ExitCode {
    let env = hooks::process_env();
    let payload = parse_json(&read_stdin());
    let Some(payload) = payload else {
        return ExitCode::from(ALLOWED_EXIT);
    };
    let command = payload
        .get("tool_input")
        .and_then(|input| input.get("command"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let refusal = match load_config(None) {
        Ok(config) => hooks::bash_refusal_for_orchestrator(command, &env, config.orchestrator_lane_name()),
        Err(_) => hooks::bash_refusal(command, &env),
    };
    match refusal {
        Some(reason) => deny(&reason),
        None => ExitCode::from(ALLOWED_EXIT),
    }
}

fn hook_agent() -> ExitCode {
    let state = State::load(&state_paths());
    let Some(payload) = parse_json(&read_stdin()) else {
        return ExitCode::from(ALLOWED_EXIT);
    };
    match hooks::agent_refusal(&payload, &state.status) {
        Some(reason) => deny(&reason),
        None => ExitCode::from(ALLOWED_EXIT),
    }
}

fn hook_prompt() -> ExitCode {
    let state = State::load(&state_paths());
    let mut status = state.status.clone();
    if status.config.is_none() {
        status.config = load_config(None).ok();
    }
    if let Some(line) = hooks::prompt_usage_line(&status, &state.credits, now_epoch()) {
        println!("{line}");
    }
    ExitCode::from(ALLOWED_EXIT)
}

fn status_command() -> ExitCode {
    let state = State::load(&state_paths());
    let pools = state.pools();
    let now = now_epoch();
    let age = state.status.age_seconds(now);
    let mode = state.status.mode.clone().unwrap_or_else(|| "unknown".to_string());
    let mut status = state.status.clone();
    if status.config.is_none() {
        status.config = load_config(None).ok();
    }
    let states: Vec<String> = ["claude", "codex", "grok", "google"]
        .iter()
        .map(|name| {
            let pool = pools.get(*name);
            format!("{} {}", capitalise(name), PoolReport::from(pool, false).state)
        })
        .collect();
    let stale = match age {
        Some(age) if age > 3.0 * 3600.0 => {
            format!(" STALE: last check {:.0} min ago.", age / 60.0)
        }
        _ => String::new(),
    };
    println!(
        "Token ladder: {}. Mode {mode}.{stale}",
        states.join("; ")
    );
    for plan in token_ladder::config::BONUS_RESET_PLANS {
        if let Some(note) = hooks::bonus_reset_note(&status, plan, now) {
            println!("{note}.");
        }
    }
    ExitCode::from(ALLOWED_EXIT)
}

fn reset_add_command(args: &ResetAddArgs) -> ExitCode {
    let now = now_epoch();
    if token_ladder::config::bonus_reset_key(&args.plan).is_none() {
        eprintln!("token-ladder: reset-add plan is codex or claude, got {}", args.plan);
        return ExitCode::from(USAGE_EXIT);
    }
    let Some(epoch) = token_ladder::config::parse_stamp(&args.expires) else {
        eprintln!(
            "token-ladder: reset-add needs an ISO-8601 timestamp with a timezone, got {}",
            args.expires
        );
        return ExitCode::from(USAGE_EXIT);
    };
    if epoch <= now {
        eprintln!("token-ladder: reset-add needs a future reset, {} has expired", args.expires);
        return ExitCode::from(USAGE_EXIT);
    }
    let path = match args.config.clone() {
        Some(path) => path,
        None => match token_ladder::config::local_config_path() {
            Some(path) => path,
            None => {
                eprintln!("token-ladder: reset-add has no config.local.json to write");
                return ExitCode::from(FAILED_EXIT);
            }
        },
    };
    match token_ladder::config::add_bonus_reset(&path, &args.plan, epoch, now) {
        Ok(lines) => {
            println!("Registered {} bonus reset at {}.", args.plan, iso_stamp(epoch));
            for line in lines {
                println!("{line}");
            }
            ExitCode::from(ALLOWED_EXIT)
        }
        Err(error) => {
            eprintln!("token-ladder: {error}");
            ExitCode::from(FAILED_EXIT)
        }
    }
}

fn capitalise(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn pools_command(args: &PoolsArgs) -> Result<ExitCode, String> {
    let config = load_config(args.config.as_deref())?;
    let state = State::load(&state_paths());
    let pools = load_pools(args.pools.as_deref(), &state, &config)?;
    let report = PoolsReport {
        claude: PoolReport::from(pools.get("claude"), config.is_orchestrator_pool("claude")),
        codex: PoolReport::from(pools.get("codex"), config.is_orchestrator_pool("codex")),
        grok: PoolReport::from(pools.get("grok"), false),
        google: PoolReport::from(pools.get("google"), config.is_orchestrator_pool("google")),
    };
    if args.json {
        let text = serde_json::to_string(&report).map_err(|error| error.to_string())?;
        println!("{text}");
    } else {
        println!("{}", report.claude.line("Claude"));
        println!("{}", report.codex.line("Codex"));
        println!("{}", report.grok.line("Grok"));
        println!("{}", report.google.line("Google"));
    }
    Ok(ExitCode::from(ALLOWED_EXIT))
}

fn rung_for(args: &PickArgs) -> Result<RungContext, String> {
    match args.rung.as_deref() {
        Some(value) => value
            .parse::<Rung>()
            .map(RungContext::fixed)
            .map_err(|error| error.to_string()),
        None => {
            let text = std::fs::read_to_string(&args.brief).unwrap_or_default();
            RungContext::from_brief(&text, Rung::Medium).map_err(|error| error.to_string())
        }
    }
}

fn brief_text(args: &PickArgs) -> String {
    std::fs::read_to_string(&args.brief).unwrap_or_default()
}

fn lane_pin_for(args: &PickArgs, brief: &str) -> Result<Option<LanePin>, String> {
    match args.lane.as_deref() {
        Some(value) => LanePin::fixed(value)
            .map(Some)
            .map_err(|error| error.to_string()),
        None => LanePin::from_brief(brief).map_err(|error| error.to_string()),
    }
}

fn pinned_spec(config: &Config, pin: Option<&LanePin>) -> Result<Option<LaneSpec>, String> {
    let Some(pin) = pin else {
        return Ok(None);
    };
    match picker::resolve_spec(config, &pin.spec) {
        Some(spec) if spec.usable() || config.is_orchestrator_lane(&spec) => {
            Ok(Some(spec))
        }
        Some(_) => Err(format!(
            "lane {} for {} has no command to run",
            pin.spec, pin.reason
        )),
        None => {
            let names: Vec<String> = config.lanes.iter().map(|lane| lane.lane.clone()).collect();
            Err(format!(
                "unknown lane {} for {}; lanes: {}",
                pin.spec,
                pin.reason,
                names.join(", ")
            ))
        }
    }
}

fn lane_context<'a>(
    config: &'a Config,
    pools: &'a Pools,
    credits: &'a Credits,
    limits: &'a Limits,
    now: i64,
) -> LaneContext<'a> {
    LaneContext {
        cfg: config,
        pools,
        credits,
        limits,
        now,
        status: None,
    }
}

fn plans_report(config: &Config, state: &State, pools: &Pools, json: bool) -> ExitCode {
    let now = now_epoch();
    let mut rows: Vec<Value> = Vec::new();
    for plan in &config.plans {
        let pool = plan.pool.as_deref().and_then(|name| pools.get(name));
        let credit = plan.credit.as_deref().and_then(|name| state.credits.get(name));
        let chat_only = plan.chat_only
            || plan.pool.as_deref().is_some_and(|name| config.is_orchestrator_pool(name))
            || pool.is_some_and(|pool| pool.chat_only);
        let mut row = serde_json::json!({
            "name": plan.name,
            "vendor": plan.vendor,
        });
        if let Some(row) = row.as_object_mut() {
            row.insert("pool".to_string(), serde_json::json!(plan.pool));
            row.insert("chat_only".to_string(), serde_json::json!(chat_only));
            row.insert(
                "extra_cost".to_string(),
                serde_json::json!(plan.extra_cost),
            );
        }
        if let Some(pool) = pool {
            if let Some(object) = row.as_object_mut() {
                object.insert("used_pct".to_string(), serde_json::json!(pool.used_pct));
                object.insert("pace_ratio".to_string(), serde_json::json!(pool.pace_ratio));
                object.insert("state".to_string(), serde_json::json!(pool.state_label()));
            }
        }
        if let Some(credit) = credit {
            if let Some(object) = row.as_object_mut() {
                object.insert(
                    "remaining_usd".to_string(),
                    serde_json::json!(credit.remaining_usd()),
                );
                object.insert(
                    "resets_at".to_string(),
                    serde_json::json!(credit.reset_epoch()),
                );
            }
        }
        if let Some(cycle) = plan.usd_per_cycle {
            if let Some(object) = row.as_object_mut() {
                object.insert("usd_per_cycle".to_string(), serde_json::json!(cycle));
            }
        }
        rows.push(row);
    }
    if json {
        let wire = serde_json::json!({
            "ts": now,
            "plans": rows,
            "config_path": token_ladder::config::config_path().display().to_string(),
        });
        println!("{wire}");
        return ExitCode::from(ALLOWED_EXIT);
    }
    for plan in &config.plans {
        let models = plan.included_models.join(", ");
        let places = plan.runs_on.join(" and ");
        let mut line = format!(
            "{} ({}): {models}. Runs on {places}.",
            plan.name,
            plan.vendor.clone().unwrap_or_default()
        );
        let pool = plan.pool.as_deref().and_then(|name| pools.get(name));
        if let Some(name) = plan.pool.as_deref() {
            line.push_str(&format!(" Pool: {name}."));
        }
        let chat_only = plan.chat_only
            || plan.pool.as_deref().is_some_and(|name| config.is_orchestrator_pool(name))
            || pool.is_some_and(|pool| pool.chat_only);
        if chat_only {
            line.push_str(" Chat-only / orchestrator-only; chat-only pool, never workers.");
        }
        if let Some(pool) = pool {
            if !chat_only {
                match pool.pace_ratio {
                    Some(ratio) => line.push_str(&format!(" Pace: {ratio:.2}x.")),
                    None => line.push_str(" Pace: unknown."),
                }
            }
        }
        if let Some(credit) = plan.credit.as_deref().and_then(|name| state.credits.get(name)) {
            match (credit.remaining_usd(), plan.usd_per_cycle) {
                (Some(left), Some(cycle)) => {
                    line.push_str(&format!(" ${left:.2} of ${} left this cycle.", trim_float(cycle)))
                }
                (Some(left), None) => line.push_str(&format!(" ${left:.2} left.")),
                _ => {}
            }
        }
        if let Some(extra) = plan.extra_cost.as_deref() {
            line.push_str(&format!(" Extra cost: {extra}."));
        }
        println!("{line}");
    }
    ExitCode::from(ALLOWED_EXIT)
}

fn limited_command(
    args: &PickArgs,
    config: &Config,
    lane: &str,
    now: i64,
) -> Result<ExitCode, String> {
    if config.lane(lane).is_none() {
        let names: Vec<String> = config.lanes.iter().map(|spec| spec.lane.clone()).collect();
        eprintln!(
            "plan-pick: unknown lane {lane}; lanes: {}",
            names.join(", ")
        );
        return Ok(ExitCode::from(USAGE_EXIT));
    }
    let hours = args.hours.unwrap_or(config.limited_hours);
    let reason = args.reason.as_deref().unwrap_or("manual skip");
    let until = runner::mark_limited(
        &state_paths().limits(),
        lane,
        hours,
        now as f64,
        reason,
        "manual",
        "",
    )
    .map_err(|error| error.to_string())?;
    println!(
        "Lane {lane} is skipped until {}.",
        runner::until_text(until, now as f64)
    );
    Ok(ExitCode::from(ALLOWED_EXIT))
}

fn set_credit_command(
    args: &PickArgs,
    config: &Config,
    values: &[String],
    now: i64,
) -> Result<ExitCode, String> {
    let Some(lane) = values.first() else {
        return Ok(ExitCode::from(USAGE_EXIT));
    };
    let Some(text) = values.get(1) else {
        return Ok(ExitCode::from(USAGE_EXIT));
    };
    let known = runner::credit_names(config);
    if !known.iter().any(|name| name == lane) {
        eprintln!(
            "plan-pick: --set-credit needs a credit lane, one of: {}",
            known.join(", ")
        );
        return Ok(ExitCode::from(USAGE_EXIT));
    }
    let Ok(usd) = text.trim().parse::<f64>() else {
        eprintln!("plan-pick: --set-credit needs a number of USD, got {text}");
        return Ok(ExitCode::from(USAGE_EXIT));
    };
    let at = runner::stamp_or_now(args.credit_at.as_deref(), now as f64)
        .map_err(|error| error.to_string())?;
    let source = args
        .credit_source
        .clone()
        .unwrap_or_else(|| "manual anchor".to_string());
    if !usd.is_finite() || usd < 0.0 || at > now as f64 || source.trim().is_empty() {
        eprintln!(
            "plan-pick: --set-credit needs a finite nonnegative USD balance, a nonfuture time and a source"
        );
        return Ok(ExitCode::from(USAGE_EXIT));
    }
    runner::set_credit(&state_paths().credits(), lane, usd, at, &source)
        .map_err(|error| error.to_string())?;
    println!(
        "Stored {lane} balance anchor at {} ({}).",
        iso_stamp(at as i64),
        source
    );
    Ok(ExitCode::from(ALLOWED_EXIT))
}

struct DetachedLaunch {
    unit: String,
    log: PathBuf,
    command: std::process::Command,
}

impl DetachedLaunch {
    fn new(
        args: &PickArgs,
        cwd: &Path,
        executable: &Path,
        env: &std::collections::BTreeMap<String, String>,
        now: i64,
    ) -> Self {
        let label = args.ticket.as_deref().unwrap_or_else(|| {
            cwd.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("worker")
        });
        let safe_label: String = label
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let unit = args.unit.clone()
            .unwrap_or_else(|| format!("plan-pick-{safe_label}-{now}"));
        let log = args.log.clone()
            .unwrap_or_else(|| PathBuf::from(format!("/tmp/plan-pick-{unit}.log")));
        let session = args.notify_session.as_ref()
            .or_else(|| env.get("MULTIBOT_SESSION_ID"));
        let multibot = env.get("MULTIBOT_BIN").map(PathBuf::from).or_else(|| {
            env.get("HOME")
                .map(|home| PathBuf::from(home).join(".multibot/multibotd"))
        });
        let mut command = std::process::Command::new("systemd-run");
        command
            .args(["--user", "--no-block", "--quiet", "--expand-environment=no"])
            .arg(format!("--unit={unit}"))
            .arg(format!("--working-directory={}", cwd.display()))
            .arg("--setenv=PLAN_PICK_WORKER=1");
        if let Some(session) = session {
            command.arg(format!("--setenv=MULTIBOT_SESSION_ID={session}"));
        }
        if let Some(multibot) = &multibot {
            command.arg(format!("--setenv=MULTIBOT_BIN={}", multibot.display()));
        }
        if let Some(path) = env.get("PATH") {
            command.arg(format!("--setenv=PATH={path}"));
        }
        command.args(["--", "bash", "-c", r#"unset SHIP_SESSION_NAME
log=$1
seconds=$2
multibot=$3
session=$4
label=$5
shift 5
export PLAN_PICK_TIMEOUT_SECONDS="$seconds"
PLAN_PICK_DEADLINE_UTC="$(date -u -d "+${seconds} seconds" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || true)"
export PLAN_PICK_DEADLINE_UTC
timeout "$seconds" "$@" >"$log" 2>&1
rc=$?
if [ -n "$session" ] && [ -x "$multibot" ]; then
    env -u MULTIBOT_SESSION_ID "$multibot" sessions send "$session" "[worker-done] $label finished (exit=$rc). Log: $log" >>"$log" 2>&1
fi
exit "$rc""#, "plan-pick"])
            .arg(&log)
            .arg(args.timeout.unwrap_or(1200).to_string())
            .arg(multibot.unwrap_or_default())
            .arg(session.map(String::as_str).unwrap_or_default())
            .arg(args.ticket.as_deref().unwrap_or(&unit))
            .arg(executable)
            .args(["--plan-pick", "--run"]);
        if args.json {
            command.arg("--json");
        }
        command.arg("--brief").arg(&args.brief);
        for (flag, value) in [("--rung", &args.rung), ("--lane", &args.lane)] {
            if let Some(value) = value {
                command.arg(flag).arg(value);
            }
        }
        for vendor in &args.not_vendor {
            command.arg("--not-vendor").arg(vendor);
        }
        for (flag, value) in [("--config", &args.config), ("--pools", &args.pools)] {
            if let Some(value) = value {
                command.arg(flag).arg(value);
            }
        }
        Self { unit, log, command }
    }
}

fn detached_command(args: &PickArgs) -> Result<ExitCode, String> {
    if args.brief.as_path() != Path::new(runner::DEFAULT_BRIEF) {
        return Err("--run reads brief.txt; use --brief only for dry runs".to_string());
    }
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let env = std::env::vars().collect();
    let mut launch = DetachedLaunch::new(args, &cwd, &executable, &env, now_epoch());
    let output = launch.command.output()
        .map_err(|error| format!("cannot launch systemd-run: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "systemd-run failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if args.json {
        println!("{}", serde_json::json!({"unit": launch.unit, "log": launch.log}));
    } else {
        println!("Worker launched: {}. Log: {}", launch.unit, launch.log.display());
    }
    Ok(ExitCode::from(ALLOWED_EXIT))
}

fn run_command(
    args: &PickArgs,
    config: &Config,
    state: &State,
    now: i64,
) -> Result<ExitCode, String> {
    if args.brief.as_path() != Path::new(runner::DEFAULT_BRIEF) {
        eprintln!("plan-pick: --run reads brief.txt; use --brief only for dry runs");
        return Ok(ExitCode::from(USAGE_EXIT));
    }
    let paths = state_paths();
    let credits = state.credits.clone();
    let pools = load_pools(args.pools.as_deref(), state, config)?;
    let rung = match args.rung.as_deref() {
        Some(value) => Some(
            value
                .parse::<Rung>()
                .map(RungContext::fixed)
                .map_err(|error| error.to_string())?,
        ),
        None => None,
    };
    let pin = lane_pin_for(args, &brief_text(args))?;
    let pinned = pinned_spec(config, pin.as_ref())?;
    let request = RunRequest {
        cfg: config,
        pools: &pools,
        credits: &credits,
        status: Some(&state.status),
        paths: &paths,
        brief: PathBuf::from(runner::DEFAULT_BRIEF),
        excluded: picker::vendor_exclusions(&args.not_vendor),
        rung,
        pinned,
        now: now as f64,
    };
    runner::run(&request)
        .map(ExitCode::from)
        .map_err(|error| error.to_string())
}

fn pick_command(args: &PickArgs) -> Result<ExitCode, String> {
    if args.detached {
        return detached_command(args);
    }
    if args.opencode_usage_export {
        return Ok(usage_export_command());
    }
    let config = load_config(args.config.as_deref())?;
    let state = State::load(&state_paths());
    let now = now_epoch();
    if args.burn {
        return Ok(burn_command(args, &config));
    }
    if args.pace_log.is_some() {
        return pace_log_command(args, &config);
    }
    if let Some(lane) = args.limited.as_deref() {
        return limited_command(args, &config, lane, now);
    }
    if let Some(values) = args.set_credit.as_deref() {
        return set_credit_command(args, &config, values, now);
    }
    if args.run {
        return run_command(args, &config, &state, now);
    }
    if args.read_credits.is_some() {
        return read_credits_command(args, &config);
    }
    let pools = load_pools(args.pools.as_deref(), &state, &config)?;
    let credits = state.credits.clone();
    let limits = state.limits.clone();
    let lane_ctx = lane_context(&config, &pools, &credits, &limits, now);
    let lane_ctx = LaneContext {
        status: Some(&state.status),
        ..lane_ctx
    };
    if args.plans {
        return Ok(plans_report(&config, &state, &pools, args.json));
    }
    if args.loop_interval {
        let answer = picker::loop_interval_answer(&state.status, &config, now);
        if args.json {
            let wire = serde_json::json!({"seconds": answer.seconds, "reason": answer.reason});
            println!("{wire}");
        } else {
            println!("{} {}", answer.seconds, answer.reason);
        }
        return Ok(ExitCode::from(ALLOWED_EXIT));
    }
    if args.claude_helper {
        let (allowed, reason) = picker::claude_helper_allowed(&state.status, &config, now);
        if args.json {
            let wire = serde_json::json!({"allowed": allowed, "reason": reason});
            println!("{wire}");
        } else {
            println!(
                "Claude helper: {}. Why: {reason}.",
                if allowed { "allowed" } else { "refused" }
            );
        }
        return Ok(ExitCode::from(if allowed {
            ALLOWED_EXIT
        } else {
            REFUSED_EXIT
        }));
    }
    let rung_ctx = rung_for(args)?;
    if let Some(spec) = args.lane_ok.as_deref() {
        let (allowed, reason) = picker::lane_ok(&lane_ctx, spec, Some(&rung_ctx));
        println!("{}", reason.split_whitespace().collect::<Vec<_>>().join(" "));
        return Ok(ExitCode::from(if allowed {
            ALLOWED_EXIT
        } else {
            REFUSED_EXIT
        }));
    }
    let pin = lane_pin_for(args, &brief_text(args))?;
    let pinned = pinned_spec(&config, pin.as_ref())?;
    let excluded = picker::vendor_exclusions(&args.not_vendor);
    let ctx = PickContext {
        lane: lane_ctx,
        excluded,
        pinned: pinned.as_ref(),
    };
    let result = picker::pick(&ctx, &rung_ctx);
    print_pick(&result, args.json);
    Ok(ExitCode::from(ALLOWED_EXIT))
}

fn print_pick(result: &PickResult, json: bool) {
    if json {
        match serde_json::to_string(result) {
            Ok(text) => println!("{text}"),
            Err(error) => eprintln!("token-ladder: cannot print result: {error}"),
        }
        return;
    }
    let resolved = format!(
        " Rung: {} ({}).",
        result.rung,
        result.rung_reason
    );
    match result.command.as_deref() {
        Some(command) => println!(
            "Worker plan: {}. Launch: ~/.local/bin/plan-pick --run (reads brief.txt, runs {command}, moves to the next lane on a 429). Why: {}.{resolved}",
            result.plan, result.reason
        ),
        None => println!("Worker plan: none. Why: {}.{resolved}", result.reason),
    }
}

fn raw_config(path: Option<&Path>) -> Result<Value, String> {
    let path = match path {
        Some(path) => path.to_path_buf(),
        None => token_ladder::config::config_path(),
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))?;
    let local = match std::env::var_os("TOKEN_LADDER_LOCAL_CONFIG") {
        Some(_) => token_ladder::config::local_config_path(),
        None => {
            let beside = path.with_file_name("config.local.json");
            if beside.is_file() {
                Some(beside)
            } else {
                None
            }
        }
    };
    if let Some(local) = local.filter(|local| local.is_file()) {
        if let Ok(text) = std::fs::read_to_string(&local) {
            if let Ok(overlay) = serde_json::from_str::<Value>(&text) {
                token_ladder::config::merge_objects(&mut value, overlay);
            }
        }
    }
    Ok(value)
}

fn collect_request<'a>(env: &'a usage::Env, cfg: &'a Value, now: f64) -> collect::CollectRequest<'a> {
    collect::CollectRequest { env, cfg, now }
}

fn collect_command(path: Option<&Path>) -> Result<ExitCode, String> {
    let env = usage::Env::from_process();
    let cfg = raw_config(path)?;
    let now = usage::now_epoch();
    collect::collect(&collect_request(&env, &cfg, now))?;
    Ok(ExitCode::from(ALLOWED_EXIT))
}

fn mode_command(args: &ModeArgs, path: Option<&Path>) -> Result<ExitCode, String> {
    let env = usage::Env::from_process();
    let cfg = raw_config(path)?;
    let now = usage::now_epoch();
    let code = collect::set_mode(&collect_request(&env, &cfg, now), &args.mode)?;
    Ok(ExitCode::from(code.clamp(0, 255) as u8))
}

fn route_command(args: &RouteArgs) -> ExitCode {
    let env = usage::Env::from_process();
    let (destination, command, mode) = collect::routes(&env, &args.repo);
    if args.json {
        let payload = serde_json::json!({
            "destination": destination,
            "command": command,
            "mode": mode,
            "repo": args.repo,
        });
        println!("{payload}");
    } else {
        println!("{destination}\t{command}");
    }
    ExitCode::from(ALLOWED_EXIT)
}

fn grok_set_command(args: &GrokSetArgs) -> Result<ExitCode, String> {
    let Some(pct) = args.pct.or(args.used_pct) else {
        return Err("usage: token-ladder grok-set <used_pct> [--reset <iso>]".to_string());
    };
    let env = usage::Env::from_process();
    let reset = args.reset.as_deref().or(args.resets_at.as_deref());
    match collect::grok_set(&env, pct, reset, usage::now_epoch()) {
        Ok(message) => {
            println!("{message}");
            Ok(ExitCode::from(ALLOWED_EXIT))
        }
        Err(message) => {
            eprintln!("{message}");
            Ok(ExitCode::from(USAGE_EXIT))
        }
    }
}

fn usage_export_command() -> ExitCode {
    let env = usage::Env::from_process();
    match ledger::fetch_usage_export(&env) {
        Ok(text) => {
            print!("{text}");
            ExitCode::from(ALLOWED_EXIT)
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(FAILED_EXIT)
        }
    }
}

fn burn_command(args: &PickArgs, config: &Config) -> ExitCode {
    let env = usage::Env::from_process();
    let report = ledger::burn_report(&env, config, usage::now_epoch());
    if args.json {
        println!("{report}");
    } else {
        for line in ledger::burn_lines(&report) {
            println!("{line}");
        }
    }
    ExitCode::from(ALLOWED_EXIT)
}

fn pace_log_command(args: &PickArgs, config: &Config) -> Result<ExitCode, String> {
    let state = State::load(&state_paths());
    let pools = load_pools(args.pools.as_deref(), &state, config)?;
    let env = usage::Env::from_process();
    let path = match args.pace_log.as_deref() {
        Some(text) if !text.is_empty() => PathBuf::from(text),
        _ => ledger::launches_path(&env),
    };
    let report = ledger::pace_log(&pools, config, usage::now_epoch(), &path);
    if args.json {
        println!("{report}");
    } else {
        for line in ledger::pace_log_lines(&report) {
            println!("{line}");
        }
    }
    Ok(ExitCode::from(ALLOWED_EXIT))
}

fn read_credits_command(args: &PickArgs, config: &Config) -> Result<ExitCode, String> {
    let env = usage::Env::from_process();
    let names = match args.read_credits.as_deref() {
        Some(names) if !names.is_empty() => names.to_vec(),
        _ => ledger::credit_lane_names(config),
    };
    let (line, failures) = ledger::read_credits_command(&env, config, &names, usage::now_epoch())?;
    for failure in failures {
        eprintln!("{failure}");
    }
    if !line.is_empty() {
        println!("{line}");
    }
    Ok(ExitCode::from(ALLOWED_EXIT))
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    match &cli.command {
        Command::Status => Ok(status_command()),
        Command::Collect => collect_command(None),
        Command::Mode(args) => mode_command(args, None),
        Command::Route(args) => Ok(route_command(args)),
        Command::GrokSet(args) => grok_set_command(args),
        Command::Pools(args) => pools_command(args),
        Command::Pick(args) => pick_command(args),
        Command::ResetAdd(args) => Ok(reset_add_command(args)),
        Command::HookBash => Ok(hook_bash()),
        Command::HookPrompt => Ok(hook_prompt()),
        Command::HookAgent => Ok(hook_agent()),
    }
}

fn plan_pick(rest: Vec<String>) -> ExitCode {
    let args = match PlanPickCli::try_parse_from(
        std::iter::once("plan-pick".to_string()).chain(rest),
    ) {
        Ok(cli) => cli.args,
        Err(error) => {
            let _ = error.print();
            return clap_exit(&error);
        }
    };
    if args.cloud && args.lane_ok.is_none() {
        eprintln!("plan-pick: --cloud requires --lane-ok");
        return ExitCode::from(USAGE_EXIT);
    }
    match pick_command(&args) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("plan-pick: {message}");
            ExitCode::from(FAILED_EXIT)
        }
    }
}

fn dispatch() -> ExitCode {
    let mut argv: Vec<String> = std::env::args().collect();
    if argv.is_empty() {
        return ExitCode::from(FAILED_EXIT);
    }
    let invoked = std::path::Path::new(&argv[0])
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("token-ladder")
        .to_string();
    if invoked == "plan-pick" {
        return plan_pick(argv.split_off(1));
    }
    if let Some(index) = argv.iter().position(|arg| arg == "--plan-pick") {
        argv.remove(index);
        return plan_pick(argv.split_off(1));
    }
    match Cli::try_parse_from(&argv) {
        Ok(cli) => match run(cli) {
            Ok(code) => code,
            Err(message) => {
                eprintln!("token-ladder: {message}");
                ExitCode::from(FAILED_EXIT)
            }
        },
        Err(error) => {
            let _ = error.print();
            clap_exit(&error)
        }
    }
}

fn clap_exit(error: &clap::Error) -> ExitCode {
    if error.exit_code() == 0 {
        return ExitCode::SUCCESS;
    }
    ExitCode::from(FAILED_EXIT)
}

fn main() -> ExitCode {
    dispatch()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use token_ladder::config::LimitEntry;
    use token_ladder::config::Stampish;
    use token_ladder::config::Status;
    use token_ladder::domain::Role;
    use token_ladder::LaneSpec;

    #[test]
    fn detached_builder_forwards_worker_flags_and_parent_environment() {
        let args = PlanPickCli::try_parse_from([
            "plan-pick", "--detached", "--run", "--rung", "hard", "--lane", "codex",
            "--not-vendor", "anthropic", "--not-vendor", "google", "--config", "config with 'quotes'.json",
            "--pools", "pools.json", "--json", "--unit", "custom-unit", "--log", "worker log.txt",
            "--timeout", "42", "--ticket", "VSTA-379", "--notify-session", "explicit-parent",
        ]).unwrap().args;
        let env = std::collections::BTreeMap::from([
            ("MULTIBOT_SESSION_ID".to_string(), "env-parent".to_string()),
            ("MULTIBOT_BIN".to_string(), "/some path/multibotd".to_string()),
            ("PATH".to_string(), "/custom/bin:/usr/bin".to_string()),
        ]);
        let launch = DetachedLaunch::new(&args, Path::new("/repo with spaces"), Path::new("/bin/token-ladder"), &env, 123);
        assert_eq!(launch.unit, "custom-unit");
        assert_eq!(launch.log, Path::new("worker log.txt"));
        let argv: Vec<_> = launch.command.get_args().map(|arg| arg.to_str().unwrap()).collect();
        for arg in ["--user", "--no-block", "--expand-environment=no", "--unit=custom-unit",
            "--working-directory=/repo with spaces", "--setenv=MULTIBOT_SESSION_ID=explicit-parent",
            "--setenv=MULTIBOT_BIN=/some path/multibotd", "--setenv=PLAN_PICK_WORKER=1",
            "--setenv=PATH=/custom/bin:/usr/bin"] {
            assert!(argv.contains(&arg), "{arg}: {argv:?}");
        }
        assert!(!argv.contains(&"--detached"));
        assert!(!argv.contains(&"--notify-session"));
        let shell = argv[argv.iter().position(|arg| *arg == "-c").unwrap() + 1];
        assert!(shell.contains("env -u MULTIBOT_SESSION_ID"));
        assert!(shell.contains("unset SHIP_SESSION_NAME"));
        assert!(shell.contains("export PLAN_PICK_TIMEOUT_SECONDS=\"$seconds\""));
        assert!(shell.contains("export PLAN_PICK_DEADLINE_UTC"));
        let start = argv.iter().position(|arg| *arg == "--plan-pick").unwrap();
        let inner = PlanPickCli::try_parse_from(std::iter::once("plan-pick").chain(argv[start + 1..].iter().copied())).unwrap().args;
        assert!(inner.run);
        assert!(!inner.detached);
        assert!(inner.json);
        assert_eq!(inner.rung, args.rung);
        assert_eq!(inner.lane, args.lane);
        assert_eq!(inner.not_vendor, args.not_vendor);
        assert_eq!(inner.config, args.config);
        assert_eq!(inner.pools, args.pools);
    }

    #[test]
    fn detached_builder_defaults_to_parent_env_home_binary_and_twenty_minutes() {
        let args = PlanPickCli::try_parse_from(["plan-pick", "--detached"]).unwrap().args;
        let env = std::collections::BTreeMap::from([
            ("HOME".to_string(), "/test home".to_string()),
            ("MULTIBOT_SESSION_ID".to_string(), "env-parent".to_string()),
        ]);
        let launch = DetachedLaunch::new(&args, Path::new("/repo/test dir"), Path::new("/bin/token-ladder"), &env, 123);
        assert_eq!(launch.unit, "plan-pick-test-dir-123");
        assert_eq!(launch.log, Path::new("/tmp/plan-pick-plan-pick-test-dir-123.log"));
        let argv: Vec<_> = launch.command.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert!(argv.contains(&"--setenv=MULTIBOT_SESSION_ID=env-parent"));
        assert!(argv.contains(&"--setenv=MULTIBOT_BIN=/test home/.multibot/multibotd"));
        assert!(argv.contains(&"1200"));
        let no_parent = DetachedLaunch::new(&args, Path::new("/repo"), Path::new("/bin/token-ladder"), &Default::default(), 123);
        assert!(!no_parent.command.get_args().any(|arg| arg.to_string_lossy().starts_with("--setenv=MULTIBOT_SESSION_ID=")));
    }

    #[test]
    fn detached_shell_keeps_values_literal_and_pings_with_exit_status() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("plan-pick-detached-shell-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let worker = root.join("worker 'quoted' $binary");
        let multibot = root.join("multibot 'quoted' $binary");
        std::fs::write(&worker, "#!/bin/sh\nprintf '%s\\n' \"${SHIP_SESSION_NAME-unset}\"; printf '%s\\n' \"$@\"; exit \"$WORKER_EXIT\"\n").unwrap();
        std::fs::write(&multibot, "#!/bin/sh\n[ \"${MULTIBOT_SESSION_ID-unset}\" = unset ] || exit 99\nprintf '%s\\n' \"$@\" > \"$PING_LOG\"\n").unwrap();
        for path in [&worker, &multibot] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let ticket = "VSTA-379 '$(touch pwned); $HOME";
        let config = "config '$(touch pwned); $HOME.json";
        let args = PlanPickCli::try_parse_from([
            "plan-pick", "--detached", "--ticket", ticket, "--config", config,
            "--log", "worker 'quoted' $log.txt", "--timeout", "42",
        ]).unwrap().args;
        let env = std::collections::BTreeMap::from([
            ("MULTIBOT_BIN".to_string(), multibot.to_str().unwrap().to_string()),
            ("MULTIBOT_SESSION_ID".to_string(), "parent '$(touch pwned)".to_string()),
        ]);
        let launch = DetachedLaunch::new(&args, &root, &worker, &env, 123);
        let argv: Vec<_> = launch.command.get_args().collect();
        let bash = argv.iter().position(|arg| *arg == "bash").unwrap();
        for code in [0, 42, 124] {
            let output = std::process::Command::new("bash")
                .args(&argv[bash + 1..])
                .current_dir(&root)
                .env("MULTIBOT_SESSION_ID", "parent")
                .env("SHIP_SESSION_NAME", "owner")
                .env("WORKER_EXIT", code.to_string())
                .env("PING_LOG", root.join("ping.txt"))
                .output().unwrap();
            assert_eq!(output.status.code(), Some(code), "{output:?}");
            let log = std::fs::read_to_string(root.join(&launch.log)).unwrap();
            assert_eq!(log, format!("unset\n--plan-pick\n--run\n--brief\nbrief.txt\n--config\n{config}\n"));
            let ping = std::fs::read_to_string(root.join("ping.txt")).unwrap();
            assert_eq!(ping, format!("sessions\nsend\nparent '$(touch pwned)\n[worker-done] {ticket} finished (exit={code}). Log: {}\n", launch.log.display()));
            assert!(!root.join("pwned").exists());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detached_shell_exports_timeout_seconds_and_utc_deadline() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("plan-pick-detached-budget-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let worker = root.join("worker");
        std::fs::write(&worker, "#!/bin/sh\nprintf '%s\\n' \"$PLAN_PICK_TIMEOUT_SECONDS\" \"$PLAN_PICK_DEADLINE_UTC\"\n").unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let args = PlanPickCli::try_parse_from([
            "plan-pick", "--detached", "--timeout", "1200", "--log", "worker.log", "--ticket", "VSTA-484",
        ]).unwrap().args;
        let launch = DetachedLaunch::new(&args, &root, &worker, &Default::default(), 123);
        let before = chrono::Utc::now().timestamp();
        let argv: Vec<_> = launch.command.get_args().collect();
        let bash = argv.iter().position(|arg| *arg == "bash").unwrap();
        let output = std::process::Command::new("bash")
            .args(&argv[bash + 1..])
            .current_dir(&root)
            .output()
            .unwrap();
        let after = chrono::Utc::now().timestamp();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let log = std::fs::read_to_string(root.join(&launch.log)).unwrap();
        let mut lines = log.lines();
        assert_eq!(lines.next(), Some("1200"));
        let deadline = lines.next().unwrap();
        let stamp = chrono::DateTime::parse_from_rfc3339(deadline).unwrap().timestamp();
        assert!((before + 1198..=after + 1202).contains(&stamp), "{deadline}");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn lane(name: &str, pool: Option<&str>, credit: Option<&str>, chat_only: bool) -> LaneSpec {
        LaneSpec {
            lane: name.to_string(),
            pool: pool.map(str::to_string),
            credit: credit.map(str::to_string),
            command: format!("run {name}"),
            chat_only,
            ..LaneSpec::default()
        }
    }

    fn config() -> Config {
        Config {
            lanes: vec![
                lane("antigravity", Some("google"), None, true),
                lane("commandcode", None, Some("commandcode"), false),
                lane("codex", Some("codex"), None, false),
            ],
            ..Config::default()
        }
    }

    fn state(status_json: &str, credits_json: &str) -> State {
        State {
            status: Status::parse(status_json, "status.json").unwrap(),
            credits: serde_json::from_str(credits_json).unwrap(),
            limits: Limits::new(),
        }
    }

    #[test]
    fn credit_pool_turns_a_balance_into_a_pool_state() {
        let entry = token_ladder::CreditEntry {
            usd: Some(14.24),
            limit_usd: Some(110.0),
            resets_at: Some(Stampish::Text("2026-12-05T08:00:00Z".to_string())),
            ..token_ladder::CreditEntry::default()
        };
        let pool = credit_pool(&entry, &Config::default()).unwrap();
        assert_eq!(pool.state_label(), "ON");
        assert_eq!(pool.credits_usd, Some(14.24));
        assert_eq!(pool.reset_epoch(), Some(1796457600));
        assert!(pool.used_pct.unwrap() > 87.0);
        let low = token_ladder::CreditEntry {
            usd: Some(0.68),
            ..token_ladder::CreditEntry::default()
        };
        assert_eq!(
            credit_pool(&low, &Config::default()).unwrap().state_label(),
            "OFF"
        );
    }

    #[test]
    fn with_credit_pools_fills_missing_credit_lanes() {
        let mut pools = Pools::new();
        pools.insert(
            "codex".to_string(),
            Pool {
                state: Some("ON".to_string()),
                ..Pool::default()
            },
        );
        let state = state(
            r#"{"ts": 1795783606.0, "pools": {"codex": {"state": "ON", "used_pct": 56.0}}}"#,
            r#"{"vercel": {"usd": 14.24, "limit_usd": 110}}"#,
        );
        let filled = with_credit_pools(pools, &state, &Config::default());
        assert!(filled.contains_key("credit:vercel"));
        assert_eq!(filled["credit:vercel"].state_label(), "ON");
    }

    #[test]
    fn parse_pools_accepts_a_bare_pool_map_and_a_status_document() {
        let bare = parse_pools(r#"{"codex": {"state": "ON", "used_pct": 56}}"#).unwrap();
        assert_eq!(bare["codex"].state_label(), "ON");
        let document = parse_pools(
            r#"{"ts": 1795783606.0, "pools": {"claude": {"state": "OFF"}}}"#,
        )
        .unwrap();
        assert_eq!(document["claude"].state_label(), "OFF");
        let unstamped = parse_pools(r#"{"pools": {"codex": {"state": "ON"}}}"#).unwrap();
        assert_eq!(unstamped.len(), 1);
        assert_eq!(unstamped["codex"].state_label(), "ON");
        assert!(!unstamped.contains_key("pools"));
        assert!(parse_pools("nope").is_err());
    }

    #[test]
    fn pools_report_marks_google_chat_only_and_reads_missing_pools() {
        let pools = Pools::from([
            (
                "google".to_string(),
                Pool {
                    state: Some("ON".to_string()),
                    used_pct: Some(49.0),
                    chat_only: true,
                    ..Pool::default()
                },
            ),
            (
                "codex".to_string(),
                Pool {
                    state: Some("ON".to_string()),
                    used_pct: Some(56.0),
                    resets_at: Some(Stampish::Epoch(1795988288.0)),
                    ..Pool::default()
                },
            ),
        ]);
        let report = PoolsReport {
            claude: PoolReport::from(pools.get("claude"), false),
            codex: PoolReport::from(pools.get("codex"), false),
            grok: PoolReport::from(pools.get("grok"), false),
            google: PoolReport::from(pools.get("google"), true),
        };
        assert_eq!(report.claude.state, "unknown");
        assert_eq!(report.claude.used_pct, None);
        assert!(report.codex.line("Codex").starts_with("Codex: 56% used, reset 2026-11-29"));
        assert!(report.google.line("Google").contains("(chat-only)"));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["claude"]["state"], "unknown");
        assert_eq!(json["codex"]["resets_at"], 1795988288);
        assert_eq!(json["google"]["chat_only"], true);
    }

    #[test]
    fn rung_for_prefers_the_flag_then_the_brief() {
        let dir = std::env::temp_dir().join(format!("token-ladder-rust-main-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let brief = dir.join("brief.txt");
        std::fs::write(&brief, "Ticket: VSTA-342\nRung: hard\n").unwrap();
        let args = PickArgs {
            json: false,
            brief: brief.clone(),
            rung: None,
            lane: None,
            plans: false,
            lane_ok: None,
            cloud: false,
            not_vendor: vec![],
            loop_interval: false,
            claude_helper: false,
            run: false,
            detached: false,
            unit: None,
            log: None,
            timeout: None,
            ticket: None,
            notify_session: None,
            limited: None,
            set_credit: None,
            credit_at: None,
            credit_source: None,
            hours: None,
            reason: None,
            pools: None,
            config: None,
            read_credits: None,
            opencode_usage_export: false,
            burn: false,
            pace_log: None,
        };
        assert_eq!(rung_for(&args).unwrap().rung, Rung::Hard);
        let flagged = PickArgs {
            rung: Some("light".to_string()),
            ..args
        };
        assert_eq!(rung_for(&flagged).unwrap().rung, Rung::Light);
        let broken = PickArgs {
            rung: Some("turbo".to_string()),
            brief,
            ..flagged
        };
        assert!(rung_for(&broken).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_brief_defaults_to_medium() {
        let args = PickArgs {
            json: false,
            brief: PathBuf::from("/nonexistent/brief.txt"),
            rung: None,
            lane: None,
            plans: false,
            lane_ok: None,
            cloud: false,
            not_vendor: vec![],
            loop_interval: false,
            claude_helper: false,
            run: false,
            detached: false,
            unit: None,
            log: None,
            timeout: None,
            ticket: None,
            notify_session: None,
            limited: None,
            set_credit: None,
            credit_at: None,
            credit_source: None,
            hours: None,
            reason: None,
            pools: None,
            config: None,
            read_credits: None,
            opencode_usage_export: false,
            burn: false,
            pace_log: None,
        };
        let rung = rung_for(&args).unwrap();
        assert_eq!(rung.rung, Rung::Medium);
        assert_eq!(rung.source, "default");
    }

    #[test]
    fn pick_command_reaches_the_picker_without_touching_the_network() {
        let config = config();
        let pools = Pools::from([
            (
                "google".to_string(),
                Pool {
                    state: Some("ON".to_string()),
                    chat_only: true,
                    ..Pool::default()
                },
            ),
            (
                "credit:commandcode".to_string(),
                Pool {
                    state: Some("ON".to_string()),
                    pace_ratio: Some(0.86),
                    ..Pool::default()
                },
            ),
            (
                "codex".to_string(),
                Pool {
                    state: Some("ON".to_string()),
                    pace_ratio: Some(0.5),
                    ..Pool::default()
                },
            ),
        ]);
        let credits = Credits::new();
        let limits = Limits::new();
        let ctx = lane_context(&config, &pools, &credits, &limits, 1_795_783_606);
        let rung = RungContext::fixed(Rung::Medium);
        let result = picker::pick(
            &PickContext {
                lane: ctx,
                excluded: vec![],
                pinned: None,
            },
            &rung,
        );
        assert_eq!(result.plan, "commandcode");
        let role = config.lane_role(&config.lane("antigravity").unwrap());
        assert_eq!(role, Role::Orchestrator);
    }

    #[test]
    fn limit_entries_round_trip_through_the_limits_type() {
        let limits: Limits = serde_json::from_str(
            r#"{"opencode": {"until": 1796079670.0, "reason": "credit floor reached"}}"#,
        )
        .unwrap();
        let entry: &LimitEntry = &limits["opencode"];
        assert_eq!(entry.epoch(), Some(1796079670));
        assert_eq!(entry.reason().as_deref(), Some("credit floor reached"));
    }

    #[test]
    fn env_and_command_refusal_agree_on_a_nested_shell() {
        let env = hooks::Env::new();
        let input = serde_json::json!({"tool_input": {"command": "sh -c -e -- 'agy -p edit'"}});
        assert_eq!(
            hooks::command_refusal(&input, &env),
            Some(hooks::AGY_REFUSAL.to_string())
        );
    }

    #[test]
    fn state_paths_honour_the_override_directory() {
        let paths = StatePaths::under("/tmp/token-ladder-state");
        assert_eq!(
            paths.status().display().to_string(),
            "/tmp/token-ladder-state/status.json"
        );
        assert_eq!(
            paths.credits().display().to_string(),
            "/tmp/token-ladder-state/lane-credits.json"
        );
    }
}
