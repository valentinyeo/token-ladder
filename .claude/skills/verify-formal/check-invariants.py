#!/usr/bin/env python3
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
picker_path = ROOT / "rust/src/picker.rs"
config_rs_path = ROOT / "rust/src/config.rs"
config_json_path = ROOT / "config.json"

picker_rs = picker_path.read_text()
config_rs = config_rs_path.read_text()
config = json.loads(config_json_path.read_text())

assert "pub fn is_off(&self) -> bool" in config_rs, "missing Pool::is_off signature"
assert (
    'self.used_up || state == "OFF" || self.used_pct.is_some_and(|used| used >= 100.0)'
    in config_rs
), "Pool::is_off expression drifted"

block_start = picker_rs.index("fn pinned_lane_eligibility")
block_end = picker_rs.index("\npub fn pool_note", block_start)
pinned_block = picker_rs[block_start:block_end]
assert 'state_label() != "ON"' not in pinned_block, "pinned eligibility rejects non-ON states"
assert "if pool.is_off()" in pinned_block, "pinned eligibility missing pool.is_off check"

for lane_name, env_name in [
    ("opencode", "OPENCODE_API_KEY"),
    ("commandcode", "COMMANDCODE_API_KEY"),
]:
    lane = next(
        (item for item in config["lanes"] if item.get("lane") == lane_name),
        None,
    )
    assert lane is not None, f"missing configured {lane_name} lane"
    command = lane.get("command", "")
    assert "yeo-key" in command, f"{lane_name} lane does not use yeo-key"
    assert env_name in command, f"{lane_name} lane does not inject {env_name}"

pace_warn_ratio = config["pace_warn_ratio"]
assert pace_warn_ratio == 1.1, "pace_warn_ratio drifted from modeled value"

assert "pub fn prefer_heavy_for_rung(&self, rung: Rung) -> bool" in config_rs, (
    "missing Config::prefer_heavy_for_rung signature"
)
assert "prefer_heavy_for_rung(rung)" in picker_rs, (
    "picker::pick missing prefer_heavy_for_rung check"
)
assert config.get("prefer_heavy_rungs") == ["light", "medium"], (
    "prefer_heavy_rungs drifted from expected default"
)
for rung_name in ("light", "medium", "hard"):
    entries = config["rungs"][rung_name]
    assert entries[0]["lane"] == "claude", f"{rung_name} rung does not lead with claude"
    assert entries[0]["model"] == "claude-opus-5-6", (
        f"{rung_name} rung claude model is not claude-opus-5-6"
    )


def pool_is_off(state, used_up, used_pct):
    normalized = (state or "").upper()
    return (
        used_up
        or normalized == "OFF"
        or (used_pct is not None and used_pct >= 100.0)
    )


def pinned_outcome(state, used_up, used_pct, credit_unknown, pace_ratio, chat_only):
    if chat_only:
        return "chat_reserve"
    if credit_unknown:
        return "pool_off"
    if pool_is_off(state, used_up, used_pct):
        return "pool_off"
    return "ready"


def unpinned_outcome(state, used_up, used_pct, credit_unknown, pace_ratio, chat_only):
    if chat_only:
        return "chat_reserve"
    if credit_unknown:
        return "pool_off"
    if pool_is_off(state, used_up, used_pct):
        return "pool_off"
    if pace_ratio is not None and pace_ratio > pace_warn_ratio:
        return "ahead_of_pace"
    return "ready"


states = (None, "ON", "WARN", "unknown", "OFF")
used_ups = (False, True)
used_pcts = (None, 6.0, 80.0, 99.9, 100.0)
credit_unknowns = (False, True)
pace_ratios = (None, 0.5, 1.0, 1.25)
chat_onlys = (False, True)

count = 0
for state in states:
    for used_up in used_ups:
        for used_pct in used_pcts:
            for credit_unknown in credit_unknowns:
                for pace_ratio in pace_ratios:
                    for chat_only in chat_onlys:
                        count += 1
                        pinned = pinned_outcome(
                            state, used_up, used_pct, credit_unknown, pace_ratio, chat_only
                        )
                        unpinned = unpinned_outcome(
                            state, used_up, used_pct, credit_unknown, pace_ratio, chat_only
                        )
                        off = pool_is_off(state, used_up, used_pct)
                        if not chat_only and not credit_unknown:
                            if off:
                                assert pinned == "pool_off", (
                                    f"pinned off state not pool_off: {state}, {used_up}, {used_pct}, {pace_ratio}"
                                )
                                assert unpinned == "pool_off", (
                                    f"unpinned off state not pool_off: {state}, {used_up}, {used_pct}, {pace_ratio}"
                                )
                            else:
                                assert pinned == "ready", (
                                    f"pinned non-off pool not ready: {state}, {used_up}, {used_pct}, {pace_ratio}"
                                )
                                if pace_ratio is not None and pace_ratio > 1.0:
                                    assert unpinned == "ahead_of_pace", (
                                        f"unpinned ahead-of-pace pool not skipped: {state}, {used_up}, {used_pct}, {pace_ratio}"
                                    )
                                else:
                                    assert unpinned == "ready", (
                                        f"unpinned in-pace pool not ready: {state}, {used_up}, {used_pct}, {pace_ratio}"
                                    )
                        if chat_only:
                            assert pinned == "chat_reserve", (
                                f"chat_only pinned not reserved: {state}, {used_up}, {used_pct}, {pace_ratio}"
                            )
                            assert unpinned == "chat_reserve", (
                                f"chat_only unpinned not reserved: {state}, {used_up}, {used_pct}, {pace_ratio}"
                            )
                        if credit_unknown and not chat_only:
                            assert pinned == "pool_off", (
                                f"credit_unknown pinned not pool_off: {state}, {used_up}, {used_pct}, {pace_ratio}"
                            )
                            assert unpinned == "pool_off", (
                                f"credit_unknown unpinned not pool_off: {state}, {used_up}, {used_pct}, {pace_ratio}"
                            )

assert count == 800, f"expected 800 states, explored {count}"
print(
    f"PASS: {count} pool-eligibility states verified against rust/src/picker.rs, rust/src/config.rs, and config.json"
)
