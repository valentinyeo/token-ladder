---
name: verify-formal
description: Exhaustively explore bounded token-ladder pool eligibility and pinned-lane state transitions before shipping changes to rust/src/picker.rs, rust/src/config.rs, or config.json.
---

# Verify token-ladder invariants

Run from the checkout root before shipping pool-eligibility or lane-config changes.
Read `rust/src/picker.rs`, `rust/src/config.rs`, and `config.json` when changing the model.
Run `python3 .claude/skills/verify-formal/check-invariants.py`.
Require exit 0 and a `PASS` line naming the explored state count.
The checker uses only the Python standard library and performs no external commands.
Pool exploration exhausts the bounded state space across pool states (`ON`, `WARN`, `unknown`, `OFF`, missing), `used_up` (`false`, `true`), `used_pct` (`None`, `6.0`, `80.0`, `99.9`, `100.0`), `credit_unknown` (`false`, `true`), `pace_ratio` (`None`, `0.5`, `1.0`, `1.25`), `pinned` (`false`, `true`), and `chat_only` (`false`, `true`).
It also verifies the real `rust/src/picker.rs`, `rust/src/config.rs`, and `config.json` source against the modeled invariants so source-to-model drift fails immediately.

Invariants the model asserts by name:

- `Pool::is_off()` is true iff `used_up` is true, `state` is `OFF` (case-insensitive), or `used_pct >= 100.0`.
- `pinned_lane_eligibility` refuses with `pool OFF` iff `credit_unknown` is true or `pool.is_off()` is true; it never rejects `unknown` or `WARN` as `pool OFF`.
- `pool_skip` (unpinned) refuses with `pool OFF` iff `credit_unknown` or `pool.is_off()` is true, and refuses with `ahead of pace` iff `pace_ratio > pace_warn_ratio`.
- Explicit pinning ignores `pace_ratio` when `pool.is_off()` is false and `credit_unknown` is false.
- `prefer_heavy_rungs` (`["light", "medium"]`) puts `claude` (`claude-opus-5-6`) first across `light`, `medium`, and `hard` rungs while Claude's pool is live and ready, falling back to workhorses otherwise.
- Configured `opencode` and `commandcode` lanes inject their API keys through `yeo-key` rather than relying on host-local plaintext auth files.

These are bounded safety claims over pool and pin eligibility, not a proof for network I/O, clock skew, or arbitrary shell quoting.
When source paths or behavior change, run /maintain-formal-verification-skill to update this skill.
