use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use token_ladder::collect::append_history;
use token_ladder::ledger::{burn_report, month_start};
use token_ladder::usage::{history_rows, Env, JsonlCursor};
use token_ladder::Config;

struct Sandbox {
    env: Env,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "token-ladder-cursors-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let env = Env::under(root);
        std::fs::create_dir_all(&env.state).expect("state directory");
        Self { env }
    }

    fn session(&self, name: &str, caller: &str, rows: &[Value]) -> PathBuf {
        let path = self.env.home.join(".pi/agent/sessions/repo").join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("sessions directory");
        std::fs::write(
            &path,
            format!("{}\n", json!({"type": "session", "cwd": caller})),
        )
        .expect("session");
        append(&path, rows);
        path
    }

    fn cold_report(&self, now: f64) -> Value {
        std::fs::remove_file(self.env.state_file("burn-cursor.json")).expect("remove cursor");
        burn_report(&self.env, &Config::default(), now)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.env.home);
    }
}

fn append(path: &std::path::Path, rows: &[Value]) {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open append");
    for row in rows {
        writeln!(file, "{row}").expect("append row");
    }
}

fn message(id: &str, at: f64, usd: Option<f64>) -> Value {
    json!({"id": id, "message": {"role": "assistant", "provider": "vercel-ai-gateway", "timestamp": at * 1000.0, "usage": {"cost": {"total": usd}}}})
}

#[test]
fn cursor_reads_only_appends_and_keeps_partial_lines_unconsumed() {
    let sandbox = Sandbox::new("byte-offsets");
    let path = sandbox.env.state_file("input.jsonl");
    std::fs::write(&path, b"{\"n\":1}\n{\"n\":").expect("input");
    let mut cursor = JsonlCursor::default();
    let mut rows = Vec::new();
    cursor
        .read(&path, |row| {
            rows.push(row);
            true
        })
        .expect("read");
    assert_eq!(rows, vec![json!({"n": 1})]);
    assert_eq!(cursor.byte_offset, 8);
    cursor
        .read(&path, |_| panic!("old bytes reparsed"))
        .expect("unchanged read");
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("append");
    file.write_all(b"2}\ninvalid\n{\"n\":3}\n")
        .expect("finish line");
    cursor
        .read(&path, |row| {
            rows.push(row);
            true
        })
        .expect("read appended");
    assert_eq!(
        rows,
        vec![json!({"n": 1}), json!({"n": 2}), json!({"n": 3})]
    );
    assert_eq!(cursor.byte_offset, file.metadata().expect("metadata").len());
    std::fs::write(&path, b"{}\n").expect("truncate");
    rows.clear();
    cursor
        .read(&path, |row| {
            rows.push(row);
            true
        })
        .expect("truncated read");
    assert_eq!(rows, vec![json!({})]);
    let replacement = sandbox.env.state_file("replacement");
    std::fs::write(&replacement, b"{\"new\":true}\n").expect("replacement");
    std::fs::rename(replacement, &path).expect("replace inode");
    rows.clear();
    cursor
        .read(&path, |row| {
            rows.push(row);
            true
        })
        .expect("replaced read");
    assert_eq!(rows, vec![json!({"new": true})]);
}

#[test]
fn history_appends_without_replacing_and_caches_incrementally() {
    use std::os::unix::fs::MetadataExt;
    let sandbox = Sandbox::new("history");
    let now = 1_795_783_606.0;
    let path = sandbox.env.state_file("history.jsonl");
    append_history(&sandbox.env, &json!({"ts": now - 300.0}).to_string(), now)
        .expect("first append");
    let inode = std::fs::metadata(&path).expect("metadata").ino();
    assert_eq!(
        history_rows(&sandbox.env, now),
        vec![json!({"ts": now - 300.0})]
    );
    append_history(&sandbox.env, &json!({"ts": now}).to_string(), now).expect("second append");
    assert_eq!(std::fs::metadata(&path).expect("metadata").ino(), inode);
    assert_eq!(
        history_rows(&sandbox.env, now),
        vec![json!({"ts": now - 300.0}), json!({"ts": now})]
    );
    let cache: Value = serde_json::from_slice(
        &std::fs::read(sandbox.env.state_file("history-cursor.json")).expect("cache"),
    )
    .expect("JSON");
    assert_eq!(
        cache["source"]["byte_offset"],
        std::fs::metadata(&path).expect("metadata").len()
    );
    std::fs::write(&path, "{\"ts\":1}\n").expect("truncate history");
    assert_eq!(history_rows(&sandbox.env, now), vec![json!({"ts": 1})]);
    let replacement = sandbox.env.state_file("replacement");
    std::fs::write(
        &replacement,
        format!("{}\n", json!({"ts": now, "new": true})),
    )
    .expect("replacement");
    std::fs::rename(replacement, path).expect("replace");
    assert_eq!(
        history_rows(&sandbox.env, now),
        vec![json!({"ts": now, "new": true})]
    );
}

#[test]
fn history_compaction_preserves_the_daily_rate_anchor() {
    let sandbox = Sandbox::new("compaction");
    let now = 1_795_783_606.0;
    let old = json!({"ts": now - 100_000.0, "padding": "x".repeat(10 * 1024 * 1024)});
    append_history(&sandbox.env, &old.to_string(), now - 100_000.0).expect("old history");
    append_history(&sandbox.env, &json!({"ts": now - 86400.0}).to_string(), now).expect("anchor");
    append_history(&sandbox.env, &json!({"ts": now}).to_string(), now).expect("current");
    assert_eq!(
        history_rows(&sandbox.env, now),
        vec![json!({"ts": now - 86400.0}), json!({"ts": now})]
    );
    assert!(
        std::fs::metadata(sandbox.env.state_file("history.jsonl"))
            .expect("metadata")
            .len()
            < 1024
    );
}

#[test]
fn burn_incremental_totals_match_full_scan_after_append_reset_and_deletion() {
    let sandbox = Sandbox::new("burn");
    let now = 1_795_783_606.0;
    let first = message("first", now - 10.0, Some(0.25));
    let a = sandbox.session("a.jsonl", "/a", std::slice::from_ref(&first));
    let b = sandbox.session(
        "b.jsonl",
        "/b",
        &[first, message("unpriced", now - 5.0, None)],
    );
    let cfg = Config::default();
    let report = burn_report(&sandbox.env, &cfg, now);
    assert_eq!(report["by_lane"]["vercel"]["usd"], 0.25);
    assert_eq!(report["by_lane"]["vercel"]["messages"], 2);
    assert_eq!(report, burn_report(&sandbox.env, &cfg, now));
    append(&a, &[message("next", now, Some(0.5))]);
    let incremental = burn_report(&sandbox.env, &cfg, now);
    assert_eq!(incremental["by_lane"]["vercel"]["usd"], 0.75);
    assert_eq!(incremental, sandbox.cold_report(now));
    std::fs::write(&a, format!("{}\n", message("short", now, Some(1.0)))).expect("truncate");
    assert_eq!(
        burn_report(&sandbox.env, &cfg, now),
        sandbox.cold_report(now)
    );
    let replacement = sandbox.env.state_file("replacement");
    std::fs::write(
        &replacement,
        format!("{}\n", message("replacement", now, Some(2.0))),
    )
    .expect("replacement");
    std::fs::rename(replacement, &a).expect("inode replacement");
    let report = burn_report(&sandbox.env, &cfg, now);
    assert_eq!(report["by_lane"]["vercel"]["usd"], 2.25);
    assert_eq!(report, sandbox.cold_report(now));
    std::fs::remove_file(b).expect("delete session");
    let report = burn_report(&sandbox.env, &cfg, now);
    assert_eq!(report["by_lane"]["vercel"]["usd"], 2.0);
    assert_eq!(report, sandbox.cold_report(now));
    let next_month = month_start(now) + 32.0 * 86400.0;
    let report = burn_report(&sandbox.env, &cfg, next_month);
    assert!(report["by_lane"].as_object().expect("lanes").is_empty());
    assert_eq!(report, sandbox.cold_report(next_month));
}

#[test]
fn burn_preserves_full_scan_duplicate_order_and_future_message_filtering() {
    let sandbox = Sandbox::new("dedup");
    let now = 1_795_783_606.0;
    let duplicate = message("duplicate", now - 1.0, Some(0.25));
    let a = sandbox.session("a.jsonl", "/a", &[]);
    sandbox.session("b.jsonl", "/b", std::slice::from_ref(&duplicate));
    burn_report(&sandbox.env, &Config::default(), now);
    append(
        &a,
        &[
            duplicate,
            message("future", now + 100.0, Some(0.5)),
            message("past", now, Some(1.0)),
        ],
    );
    let report = burn_report(&sandbox.env, &Config::default(), now);
    assert_eq!(report["by_caller"]["/a"]["usd"], 1.25);
    assert_eq!(report, sandbox.cold_report(now));
    let report = burn_report(&sandbox.env, &Config::default(), now + 100.0);
    assert_eq!(report["by_caller"]["/a"]["usd"], 1.75);
    assert_eq!(report, sandbox.cold_report(now + 100.0));
    let report = burn_report(&sandbox.env, &Config::default(), now);
    assert_eq!(report["by_caller"]["/a"]["usd"], 1.25);
}
