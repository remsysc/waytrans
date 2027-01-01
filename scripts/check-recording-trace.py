#!/usr/bin/env python3
"""Verify hash-only WAYTRANS_TRACE JSONL for blink/fragment regressions and optional 60 fps recordings."""
from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import sys
from pathlib import Path

RAW_TEXT_KEYS = {"text", "raw_text", "translation", "source"}


def _as_int(value):
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return value
    if isinstance(value, float) and value.is_integer():
        return int(value)
    if isinstance(value, str):
        try:
            return int(value)
        except ValueError:
            return None
    return None


def _overlaps(a, b):
    if not isinstance(a, dict) or not isinstance(b, dict):
        return False
    try:
        left = max(int(a["left"]), int(b["left"]))
        top = max(int(a["top"]), int(b["top"]))
        right = min(int(a["right"]), int(b["right"]))
        bottom = min(int(a["bottom"]), int(b["bottom"]))
    except (KeyError, TypeError, ValueError):
        return False
    return right > left and bottom > top


def _normalize_relation(value):
    return str(value).replace("_", "").replace("-", "").strip().lower()


def _scan_raw_text(obj, path, errors, record_index):
    if isinstance(obj, dict):
        for key, value in obj.items():
            child_path = f"{path}.{key}" if path else str(key)
            if key in RAW_TEXT_KEYS:
                errors.append(
                    {
                        "type": "raw_text_key",
                        "record": record_index,
                        "path": child_path,
                        "key": key,
                    }
                )
            _scan_raw_text(value, child_path, errors, record_index)
    elif isinstance(obj, list):
        for idx, value in enumerate(obj):
            _scan_raw_text(value, f"{path}[{idx}]", errors, record_index)


def load_trace(path):
    records = []
    errors = []
    try:
        text = Path(path).read_text(encoding="utf-8")
    except OSError as exc:
        errors.append({"type": "trace_read_error", "path": str(path), "message": str(exc)})
        return records, errors
    for lineno, line in enumerate(text.splitlines(), 1):
        stripped = line.strip()
        if not stripped:
            continue
        try:
            value = json.loads(stripped)
        except json.JSONDecodeError as exc:
            errors.append(
                {"type": "parse_error", "line": lineno, "message": str(exc)}
            )
            continue
        if not isinstance(value, dict):
            errors.append(
                {"type": "schema_error", "line": lineno, "message": "record must be a JSON object"}
            )
            continue
        records.append(value)
    return records, errors


def _extract_items(raw_items):
    items = []
    if not isinstance(raw_items, list):
        return items
    for raw in raw_items:
        if not isinstance(raw, dict):
            continue
        rect = raw.get("rect")
        translation_hash = raw.get("translation_hash")
        if isinstance(rect, dict) and isinstance(translation_hash, str) and translation_hash:
            items.append((rect, translation_hash))
    return items


def _chronological_records(records):
    if not any(
        isinstance(record, dict) and _as_int(record.get("ts_ms")) is not None
        for record in records
    ):
        return list(records)
    indexed = list(enumerate(records))

    def sort_key(pair):
        index, record = pair
        ts = _as_int(record.get("ts_ms")) if isinstance(record, dict) else None
        if ts is None:
            return (1, 0, index)
        return (0, ts, index)

    return [record for _, record in sorted(indexed, key=sort_key)]


def _record_ts(record, index):
    if not isinstance(record, dict):
        return index
    ts = _as_int(record.get("ts_ms"))
    return ts if ts is not None else index


def _rect_tuple(rect):
    if not isinstance(rect, dict):
        return ()
    values = tuple(
        _as_int(rect.get(key)) for key in ("left", "top", "right", "bottom")
    )
    return tuple(value if value is not None else 0 for value in values)


def _visual_state(record):
    epoch = _as_int(record.get("epoch"))
    visible = bool(record.get("visible", False))
    if not visible:
        return (epoch, False, ())
    items = _extract_items(record.get("items"))
    normalized = tuple(
        sorted(
            (_rect_tuple(rect), translation_hash)
            for rect, translation_hash in items
        )
    )
    return (epoch, True, normalized)


def detect_blinks(records, blink_window_ms=1500):
    records = _chronological_records(records)
    has_overlay = any(
        isinstance(rec, dict) and rec.get("kind") == "overlay_commit"
        for rec in records
    )
    frame_kind = "overlay_commit" if has_overlay else "plan_emitted"
    plans_by_epoch = {}
    for index, rec in enumerate(records):
        if not isinstance(rec, dict) or rec.get("kind") != "plan_emitted":
            continue
        epoch = _as_int(rec.get("epoch"))
        if epoch is None:
            continue
        plans_by_epoch.setdefault(epoch, []).append(
            {
                "index": index,
                "ts": _record_ts(rec, index),
                "visible": bool(rec.get("visible", False)),
                "paused": bool(rec.get("paused", False)),
                "hidden": bool(rec.get("hidden_for_occlusion", False)),
            }
        )

    def plan_flags_for_commit(epoch, index, ts, visible):
        candidates = plans_by_epoch.get(epoch, [])
        preceding = [plan for plan in candidates if plan["ts"] <= ts]
        if not preceding:
            preceding = [plan for plan in candidates if plan["index"] < index]
        if not preceding:
            return False, False
        matching = [plan for plan in preceding if plan["visible"] == visible]
        chosen = matching[-1] if matching else preceding[-1]
        return chosen["paused"], chosen["hidden"]

    state_by_epoch = {}
    events = []
    for index, rec in enumerate(records):
        if not isinstance(rec, dict):
            continue
        kind = rec.get("kind")
        if kind != frame_kind:
            continue
        epoch = _as_int(rec.get("epoch"))
        if epoch is None:
            continue
        ts = _record_ts(rec, index)
        visible = bool(rec.get("visible", False))
        if frame_kind == "plan_emitted":
            paused = bool(rec.get("paused", False))
            hidden = bool(rec.get("hidden_for_occlusion", False))
        else:
            paused, hidden = plan_flags_for_commit(epoch, index, ts, visible)
        items = _extract_items(rec.get("items"))
        state = state_by_epoch.setdefault(
            epoch, {"last_items": [], "pending": []}
        )
        if paused or hidden:
            state["pending"] = []
            state["last_items"] = items
            continue
        current = items if visible else []
        still_pending = []
        for pending in state["pending"]:
            if ts - pending["start_ts"] > blink_window_ms:
                continue
            if any(
                hash_value == pending["hash"]
                and _overlaps(rect, pending["rect"])
                for rect, hash_value in current
            ):
                events.append(
                    {
                        "type": "BlinkEvent",
                        "record": index,
                        "epoch": epoch,
                        "translation_hash": pending["hash"],
                        "rect": pending["rect"],
                        "disappeared_at_ms": pending["start_ts"],
                        "reappeared_at_ms": ts,
                        "elapsed_ms": ts - pending["start_ts"],
                        "reason": (
                            "visible_false_between"
                            if pending.get("via_visible_false", False)
                            else "translation_disappeared_then_returned"
                        ),
                    }
                )
            else:
                if not visible:
                    pending["via_visible_false"] = True
                still_pending.append(pending)
        for last_rect, last_hash in state["last_items"]:
            present = any(
                hash_value == last_hash and _overlaps(rect, last_rect)
                for rect, hash_value in current
            )
            if present:
                continue
            duplicate = any(
                pending["hash"] == last_hash
                and _overlaps(pending["rect"], last_rect)
                for pending in still_pending
            )
            if duplicate:
                continue
            still_pending.append(
                {
                    "hash": last_hash,
                    "rect": last_rect,
                    "start_ts": ts,
                    "via_visible_false": not visible,
                }
            )
        state["pending"] = still_pending
        state["last_items"] = current
    return events


def detect_fragments(records):
    records = _chronological_records(records)
    events = []
    fragment_observations = []
    for index, rec in enumerate(records):
        if not isinstance(rec, dict) or rec.get("kind") != "ocr_observed":
            continue
        epoch = _as_int(rec.get("epoch"))
        relations = rec.get("relations")
        if epoch is None or not isinstance(relations, list):
            continue
        for relation in relations:
            if not isinstance(relation, dict):
                continue
            if _normalize_relation(relation.get("relation")) != "fragmentof":
                continue
            slot_id = _as_int(relation.get("slot_id"))
            if slot_id is None:
                continue
            fragment_observations.append(
                {
                    "record": index,
                    "epoch": epoch,
                    "parent_slot_id": slot_id,
                    "source_hash": relation.get("source_hash"),
                    "rect": relation.get("rect"),
                }
            )
    for observation in fragment_observations:
        start = observation["record"] + 1
        epoch = observation["epoch"]
        parent = observation["parent_slot_id"]
        fragment_hash = observation["source_hash"]
        fragment_rect = observation["rect"]
        for index in range(start, len(records)):
            rec = records[index]
            if not isinstance(rec, dict):
                continue
            if _as_int(rec.get("epoch")) != epoch:
                break
            kind = rec.get("kind")
            reason = None
            detail = {}
            if kind == "ocr_observed":
                relations = rec.get("relations")
                if isinstance(relations, list):
                    for relation in relations:
                        if (
                            isinstance(relation, dict)
                            and _normalize_relation(relation.get("relation")) == "unrelated"
                            and _overlaps(relation.get("rect"), fragment_rect)
                            and relation.get("source_hash") == fragment_hash
                        ):
                            reason = "unrelated_slot_spawned_on_fragment_rect"
                            detail = {
                                "source_hash": relation.get("source_hash"),
                                "rect": relation.get("rect"),
                            }
                            break
                if reason is None:
                    break
            elif kind == "slot_evicted" and _as_int(rec.get("slot_id")) == parent:
                reason = "parent_slot_evicted"
                detail = {"slot_id": parent, "group_id": rec.get("group_id"), "evict_reason": rec.get("reason")}
            elif kind == "translation_requested":
                slot_id = _as_int(rec.get("slot_id"))
                if slot_id == parent and rec.get("source_hash") == fragment_hash:
                    reason = "fragment_translation_requested"
                    detail = {"slot_id": slot_id, "source_hash": fragment_hash}
                elif (
                    slot_id is not None
                    and slot_id != parent
                    and _overlaps(rec.get("rect"), fragment_rect)
                ):
                    reason = "unrelated_slot_spawned_on_fragment_rect"
                    detail = {"slot_id": slot_id, "rect": rec.get("rect")}
            if reason:
                events.append(
                    {
                        "type": "FragmentEvent",
                        "record": index,
                        "fragment_record": observation["record"],
                        "epoch": epoch,
                        "parent_slot_id": parent,
                        "fragment_source_hash": fragment_hash,
                        "fragment_rect": fragment_rect,
                        "reason": reason,
                        "detail": detail,
                    }
                )
                break
    return events


def detect_overlay_wedge(records):
    records = _chronological_records(records)
    plan_positions = []
    commit_positions = []
    for index, rec in enumerate(records):
        if not isinstance(rec, dict):
            continue
        kind = rec.get("kind")
        if kind == "plan_emitted":
            plan_positions.append(index)
        elif kind == "overlay_commit":
            commit_positions.append(index)
    if not plan_positions or not commit_positions:
        return []
    errors = []
    last_plan_state = _visual_state(records[plan_positions[-1]])
    last_commit_state = _visual_state(records[commit_positions[-1]])
    if last_plan_state != last_commit_state:
        errors.append(
            {
                "type": "overlay_wedged",
                "reason": "final_state_mismatch",
                "plan_record": plan_positions[-1],
                "commit_record": commit_positions[-1],
                "plan_epoch": last_plan_state[0],
                "commit_epoch": last_commit_state[0],
            }
        )
    commit_idx = 0
    last_committed_state = None
    for plan_index, plan_pos in enumerate(plan_positions):
        while (
            commit_idx < len(commit_positions)
            and commit_positions[commit_idx] < plan_pos
        ):
            last_committed_state = _visual_state(
                records[commit_positions[commit_idx]]
            )
            commit_idx += 1
        rec = records[plan_pos]
        state = _visual_state(rec)
        if state == last_committed_state:
            continue
        if last_committed_state is None and not state[2]:
            continue
        next_plan_pos = len(records)
        boundary_ts = _record_ts(records[-1], len(records) - 1)
        for later_index in range(plan_index + 1, len(plan_positions)):
            later_pos = plan_positions[later_index]
            if _visual_state(records[later_pos]) != state:
                next_plan_pos = later_pos
                boundary_ts = _record_ts(records[later_pos], later_pos)
                break
        matched = False
        for commit_pos in commit_positions:
            if commit_pos <= plan_pos:
                continue
            if commit_pos >= next_plan_pos:
                break
            if _visual_state(records[commit_pos]) == state:
                matched = True
                break
        if not matched:
            elapsed = boundary_ts - _record_ts(rec, plan_pos)
            if elapsed >= 150:
                errors.append(
                    {
                        "type": "overlay_wedged",
                        "reason": "uncommitted_plan_window",
                        "record": plan_pos,
                        "epoch": state[0],
                        "elapsed_ms": elapsed,
                    }
                )
    last_commit_pos = commit_positions[-1]
    trailing_states = []
    for index in range(last_commit_pos + 1, len(records)):
        rec = records[index]
        if not isinstance(rec, dict) or rec.get("kind") != "plan_emitted":
            continue
        state = _visual_state(rec)
        if trailing_states and trailing_states[-1] != state:
            errors.append(
                {
                    "type": "overlay_wedged",
                    "reason": "consecutive_distinct_plans_without_commit",
                    "record": index,
                    "epoch": state[0],
                }
            )
            break
        trailing_states.append(state)
    return errors


def _parse_fraction(value):
    if value is None:
        return None
    if isinstance(value, (int, float)):
        return float(value)
    text = str(value).strip()
    if not text:
        return None
    if "/" in text:
        num, den = text.split("/", 1)
        try:
            denominator = float(den)
            return float(num) / denominator if denominator != 0 else None
        except ValueError:
            return None
    try:
        return float(text)
    except ValueError:
        return None


def _commit_timestamps_ms(records):
    timestamps = []
    for kind in ("overlay_commit", "plan_emitted"):
        for rec in records:
            if not isinstance(rec, dict) or rec.get("kind") != kind:
                continue
            ts = _as_int(rec.get("ts_ms"))
            if ts is not None:
                timestamps.append(ts)
        if timestamps:
            break
    return timestamps


def _extract_gray_frame(ffmpeg, path, timestamp_s):
    minutes = max(0.0, timestamp_s)
    cmd = [
        ffmpeg,
        "-v",
        "error",
        "-ss",
        f"{minutes:.3f}",
        "-i",
        str(path),
        "-frames:v",
        "1",
        "-vf",
        "scale=32:18,format=gray",
        "-f",
        "rawvideo",
        "-",
    ]
    try:
        proc = subprocess.run(cmd, capture_output=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return None
    if proc.returncode != 0 or len(proc.stdout) < 32 * 18:
        return None
    return proc.stdout[: 32 * 18]


def _sample_commit_frame_diff(ffmpeg, path, center_s, duration_s):
    before = max(0.0, center_s - 0.033)
    after = center_s + 0.033
    if duration_s is not None and duration_s > 0:
        before = min(before, max(0.0, duration_s - 0.001))
        after = min(after, max(0.0, duration_s - 0.001))
    frame_a = _extract_gray_frame(ffmpeg, path, before)
    frame_b = _extract_gray_frame(ffmpeg, path, after)
    if frame_a is None or frame_b is None:
        return None
    diff = sum(abs(a - b) for a, b in zip(frame_a, frame_b)) / len(frame_a)
    return {
        "before_s": round(before, 3),
        "after_s": round(after, 3),
        "mean_abs_diff": round(diff, 3),
        "stable": diff <= 48.0,
    }


def check_video(video_path, records):
    info = {
        "path": str(video_path),
        "exists": False,
        "ffprobe_available": False,
        "ffmpeg_available": False,
        "metadata_checked": False,
        "sampled_commit_frames": [],
    }
    errors = []
    path = Path(video_path)
    if not path.is_file():
        errors.append(
            {
                "type": "video_missing",
                "message": f"video not found: {video_path}",
            }
        )
        return info, errors
    info["exists"] = True
    ffprobe = shutil.which("ffprobe")
    ffmpeg = shutil.which("ffmpeg")
    duration_s = None
    if not ffprobe:
        errors.append(
            {
                "type": "missing_tool",
                "tool": "ffprobe",
                "message": "ffprobe is required to inspect video metadata",
            }
        )
    if not ffmpeg:
        errors.append(
            {
                "type": "missing_tool",
                "tool": "ffmpeg",
                "message": "ffmpeg is required to sample commit frames",
            }
        )
    if ffprobe:
        info["ffprobe_available"] = True
        cmd = [
            ffprobe,
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=r_frame_rate,avg_frame_rate,width,height,nb_frames,duration:format=duration",
            "-of",
            "json",
            str(path),
        ]
        try:
            proc = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
        except (OSError, subprocess.TimeoutExpired) as exc:
            errors.append({"type": "ffprobe_error", "message": str(exc)})
            proc = None
        if proc is not None:
            if proc.returncode == 0:
                data = {}
                try:
                    data = json.loads(proc.stdout or "{}")
                except json.JSONDecodeError:
                    data = {}
                streams = data.get("streams") or []
                if streams:
                    stream = streams[0]
                    fps = _parse_fraction(stream.get("avg_frame_rate"))
                    if fps is None:
                        fps = _parse_fraction(stream.get("r_frame_rate"))
                    info["frame_rate"] = stream.get("avg_frame_rate") or stream.get("r_frame_rate")
                    if fps is not None:
                        info["fps"] = round(fps, 3)
                        if not 59.0 <= fps <= 61.0:
                            errors.append(
                                {
                                    "type": "video_fps",
                                    "message": f"expected about 60 fps, parsed {fps:.3f} fps",
                                }
                            )
                    else:
                        errors.append(
                            {"type": "video_fps", "message": "unable to parse video frame rate"}
                        )
                    info["width"] = stream.get("width")
                    info["height"] = stream.get("height")
                    info["nb_frames"] = stream.get("nb_frames")
                    fmt = data.get("format") or {}
                    raw_duration = fmt.get("duration") or stream.get("duration")
                    if raw_duration is not None:
                        try:
                            duration_s = float(raw_duration)
                            info["duration_s"] = round(duration_s, 3)
                        except (TypeError, ValueError):
                            duration_s = None
                    info["metadata_checked"] = True
                else:
                    errors.append(
                        {"type": "video_stream", "message": "no video stream found"}
                    )
            else:
                errors.append(
                    {
                        "type": "ffprobe_error",
                        "message": (proc.stderr or "ffprobe failed").strip(),
                    }
                )
    if ffmpeg:
        info["ffmpeg_available"] = True
        commit_times = _commit_timestamps_ms(records)
        if commit_times:
            sample_count = min(len(commit_times), 4)
            step = max(1, len(commit_times) // sample_count)
            chosen = commit_times[::step][:sample_count]
            base_ts = commit_times[0]
            samples = []
            for ts in chosen:
                relative_s = max(0.0, (ts - base_ts) / 1000.0)
                if duration_s is not None and duration_s > 0:
                    if relative_s > duration_s + 1.0:
                        errors.append(
                            {
                                "type": "trace_video_duration_mismatch",
                                "t_s": round(relative_s, 3),
                                "duration_s": round(duration_s, 3),
                                "message": (
                                    f"trace timestamp {relative_s:.3f}s exceeds "
                                    f"video duration {duration_s:.3f}s"
                                ),
                            }
                        )
                        continue
                    if duration_s < relative_s <= duration_s + 1.0:
                        relative_s = max(0.0, duration_s - 0.034)
                sample = _sample_commit_frame_diff(ffmpeg, path, relative_s, duration_s)
                if sample is not None:
                    samples.append({"t_s": round(relative_s, 3), **sample})
            info["sampled_commit_frames"] = samples
            if samples:
                mean_diff = sum(s["mean_abs_diff"] for s in samples) / len(samples)
                info["mean_commit_frame_diff"] = round(mean_diff, 3)
                info["commit_frames_stable"] = all(s["stable"] for s in samples)
                if info["commit_frames_stable"] is False:
                    errors.append(
                        {
                            "type": "commit_frame_unstable",
                            "message": "sampled commit frames changed beyond the stability threshold",
                            "unstable_samples": [
                                sample for sample in samples if not sample["stable"]
                            ],
                        }
                    )
    return info, errors


def check_records(
    records,
    blink_window_ms=1500,
    video_path=None,
    min_overlay_commits=0,
    allow_zero_commits=False,
):
    ordered_records = _chronological_records(records)
    blink_events = detect_blinks(ordered_records, blink_window_ms)
    fragment_events = detect_fragments(ordered_records)
    leak_errors = []
    for index, rec in enumerate(ordered_records, 1):
        _scan_raw_text(rec, "", leak_errors, index)
    overlay_commit_count = sum(
        1
        for rec in ordered_records
        if isinstance(rec, dict) and rec.get("kind") == "overlay_commit"
    )
    nonempty_plan_count = sum(
        1
        for rec in ordered_records
        if isinstance(rec, dict)
        and rec.get("kind") == "plan_emitted"
        and _extract_items(rec.get("items"))
    )
    if (
        nonempty_plan_count > 0
        and overlay_commit_count == 0
        and not allow_zero_commits
    ):
        leak_errors.append(
            {
                "type": "no_overlay_commits_for_plans",
                "plan_emitted_count": nonempty_plan_count,
                "overlay_commit_count": overlay_commit_count,
            }
        )
    if overlay_commit_count < min_overlay_commits:
        leak_errors.append(
            {
                "type": "insufficient_overlay_commits",
                "count": overlay_commit_count,
                "minimum": min_overlay_commits,
            }
        )
    leak_errors.extend(detect_overlay_wedge(ordered_records))
    video_info = None
    if video_path is not None:
        video_info, video_errors = check_video(video_path, ordered_records)
        leak_errors.extend(video_errors)
    return {
        "ok": not blink_events and not fragment_events and not leak_errors,
        "record_count": len(ordered_records),
        "blink_events": blink_events,
        "fragment_events": fragment_events,
        "leak_errors": leak_errors,
        "video": video_info,
    }


def run_checker(
    trace_path,
    video_path=None,
    blink_window_ms=1500,
    min_overlay_commits=0,
    allow_zero_commits=False,
):
    records, parse_errors = load_trace(trace_path)
    result = check_records(
        records,
        blink_window_ms,
        video_path,
        min_overlay_commits,
        allow_zero_commits,
    )
    if parse_errors:
        result["leak_errors"] = parse_errors + result["leak_errors"]
        result["ok"] = (
            not result["blink_events"]
            and not result["fragment_events"]
            and not result["leak_errors"]
        )
    return result


def format_report(result):
    lines = []
    for event in result["blink_events"]:
        lines.append(
            "BlinkEvent record={record} epoch={epoch} hash={translation_hash} "
            "rect={rect} disappeared_at_ms={disappeared_at_ms} "
            "reappeared_at_ms={reappeared_at_ms} elapsed_ms={elapsed_ms}".format(**event)
        )
    for event in result["fragment_events"]:
        lines.append(
            "FragmentEvent record={record} fragment_record={fragment_record} "
            "epoch={epoch} parent_slot_id={parent_slot_id} "
            "fragment_hash={fragment_source_hash} reason={reason} detail={detail}".format(
                **event
            )
        )
    for error in result["leak_errors"]:
        lines.append("TraceError {error}".format(error=json.dumps(error, ensure_ascii=False)))
    video = result.get("video")
    if video is not None:
        lines.append("Video {meta}".format(meta=json.dumps(video, ensure_ascii=False)))
    lines.append(
        "Summary: records={record_count} blink_events={blink} "
        "fragment_events={fragment} leak_errors={leaks} ok={ok}".format(
            record_count=result["record_count"],
            blink=len(result["blink_events"]),
            fragment=len(result["fragment_events"]),
            leaks=len(result["leak_errors"]),
            ok=result["ok"],
        )
    )
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(
        prog="check-recording-trace.py",
        description=(
            "Check WAYTRANS_TRACE JSONL for blink/fragment regressions, raw text leaks, "
            "and optional 60 fps recording metadata."
        ),
    )
    parser.add_argument("--trace", type=Path, required=True, help="Path to trace JSONL.")
    parser.add_argument(
        "--video", type=Path, default=None, help="Optional 60 fps recording to inspect."
    )
    parser.add_argument(
        "--blink-window-ms",
        type=int,
        default=1500,
        help="Maximum disappearance-to-reappearance window in milliseconds.",
    )
    parser.add_argument(
        "--min-overlay-commits",
        type=int,
        default=0,
        help="Minimum number of overlay_commit records required.",
    )
    parser.add_argument(
        "--allow-zero-commits",
        action="store_true",
        help="Allow plan_emitted records without any overlay_commit records.",
    )
    parser.add_argument(
        "--json", action="store_true", dest="json_output", help="Print JSON summary."
    )
    args = parser.parse_args(argv)
    result = run_checker(
        args.trace,
        args.video,
        args.blink_window_ms,
        args.min_overlay_commits,
        args.allow_zero_commits,
    )
    if args.json_output:
        print(json.dumps(result, ensure_ascii=False, indent=2))
    else:
        print(format_report(result))
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
