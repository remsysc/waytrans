import hashlib
import importlib.util
import io
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "check-recording-trace.py"
SPEC = importlib.util.spec_from_file_location("check_recording_trace", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
checker = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(checker)


def h(name):
    return hashlib.sha256(name.encode("utf-8")).hexdigest()[:16]


def rect(x, y, w, hgt):
    return {"left": x, "top": y, "right": x + w, "bottom": y + hgt}


def item(hash_value, box):
    return {"rect": box, "translation_hash": hash_value}


def ocr_observed(ts, epoch, relations, block_count=None):
    return {
        "ts_ms": ts,
        "kind": "ocr_observed",
        "epoch": epoch,
        "block_count": len(relations) if block_count is None else block_count,
        "relations": relations,
    }


def plan_emitted(ts, epoch, items, visible=True, paused=False, hidden=False):
    return {
        "ts_ms": ts,
        "kind": "plan_emitted",
        "epoch": epoch,
        "visible": visible,
        "paused": paused,
        "hidden_for_occlusion": hidden,
        "occluding_count": 0,
        "items": items,
    }


def overlay_commit(ts, epoch, items, visible=True, buffer_slot=0):
    return {
        "ts_ms": ts,
        "kind": "overlay_commit",
        "epoch": epoch,
        "visible": visible,
        "buffer_slot": buffer_slot,
        "occluding_count": 0,
        "items": items,
    }


def frame(ts, epoch, items, visible=True, paused=False, hidden=False):
    return [
        plan_emitted(ts, epoch, items, visible=visible, paused=paused, hidden=hidden),
        overlay_commit(ts, epoch, items, visible=visible),
    ]


def clean_trace():
    dialogue_rect = rect(100, 400, 300, 60)
    fragment_rect = rect(100, 400, 140, 60)
    choice_one_rect = rect(100, 460, 200, 40)
    choice_two_rect = rect(100, 520, 200, 40)
    moved_rect = rect(130, 400, 300, 60)
    d1 = h("dialogue-one-ja")
    d2 = h("dialogue-two-ja")
    c1 = h("choice-one-ja")
    c2 = h("choice-two-ja")
    frag = h("fragment-ja")
    records = []
    records.extend(frame(0, 1, [item(d1, dialogue_rect)]))
    records.extend(frame(16, 1, [item(d1, dialogue_rect)]))
    records.append(
        ocr_observed(
            24,
            1,
            [
                {
                    "relation": "FragmentOf",
                    "slot_id": 1,
                    "source_hash": frag,
                    "rect": fragment_rect,
                },
                {
                    "relation": "Same",
                    "slot_id": 1,
                    "source_hash": d1,
                    "rect": dialogue_rect,
                },
            ],
        )
    )
    records.extend(frame(32, 1, [item(d1, dialogue_rect)]))
    records.extend(
        frame(
            48,
            1,
            [item(d1, dialogue_rect), item(c1, choice_one_rect), item(c2, choice_two_rect)],
        )
    )
    records.extend(
        frame(
            64,
            1,
            [item(c2, choice_two_rect), item(c1, choice_one_rect), item(d1, dialogue_rect)],
        )
    )
    records.extend(frame(80, 1, [item(d1, dialogue_rect)]))
    records.extend(frame(104, 1, [item(d1, moved_rect)]))
    records.extend(frame(120, 1, [item(d2, moved_rect)]))
    records.extend(frame(136, 1, [item(d2, moved_rect)], visible=False, paused=True))
    records.extend(frame(152, 1, [item(d2, moved_rect)]))
    return records


def write_trace(directory, records):
    path = Path(directory) / "trace.jsonl"
    lines = [json.dumps(record, separators=(",", ":")) for record in records]
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path


class RecordingTraceCheckerTests(unittest.TestCase):
    def test_clean_end_to_end_trace_passes(self):
        records = clean_trace()
        result = checker.check_records(records)
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["blink_events"], [])
        self.assertEqual(result["fragment_events"], [])
        self.assertEqual(result["leak_errors"], [])
        with tempfile.TemporaryDirectory() as tmp:
            path = write_trace(tmp, records)
            out = io.StringIO()
            with redirect_stdout(out):
                code = checker.main(["--trace", str(path), "--json"])
            self.assertEqual(code, 0, out.getvalue())
            parsed = json.loads(out.getvalue())
            self.assertTrue(parsed["ok"])
            self.assertEqual(parsed["blink_events"], [])
            self.assertEqual(parsed["fragment_events"], [])

    def test_clean_engine_only_plan_trace_passes(self):
        records = [
            record
            for record in clean_trace()
            if record["kind"] != "overlay_commit"
        ]
        result = checker.check_records(records, allow_zero_commits=True)
        self.assertTrue(result["ok"], result)

    def test_plans_only_trace_fails_without_commits_by_default(self):
        records = [
            record
            for record in clean_trace()
            if record["kind"] != "overlay_commit"
        ]
        result = checker.check_records(records)
        self.assertFalse(result["ok"])
        self.assertTrue(
            any(
                err.get("type") == "no_overlay_commits_for_plans"
                for err in result["leak_errors"]
            ),
            result,
        )
        allowed = checker.check_records(records, allow_zero_commits=True)
        self.assertTrue(allowed["ok"], allowed)
        with tempfile.TemporaryDirectory() as tmp:
            path = write_trace(tmp, records)
            out = io.StringIO()
            with redirect_stdout(out):
                code = checker.main(["--trace", str(path), "--json"])
            self.assertEqual(code, 1, out.getvalue())
            parsed = json.loads(out.getvalue())
            self.assertFalse(parsed["ok"])
            self.assertTrue(
                any(
                    err.get("type") == "no_overlay_commits_for_plans"
                    for err in parsed["leak_errors"]
                ),
                parsed,
            )
            out = io.StringIO()
            with redirect_stdout(out):
                code = checker.main(
                    ["--trace", str(path), "--json", "--allow-zero-commits"]
                )
            self.assertEqual(code, 0, out.getvalue())
            parsed = json.loads(out.getvalue())
            self.assertTrue(parsed["ok"], parsed)

    def test_explicit_video_missing_tools_fails_closed(self):
        records = clean_trace()
        with tempfile.TemporaryDirectory() as tmp:
            trace_path = write_trace(tmp, records)
            video = Path(tmp) / "clip.mp4"
            video.write_bytes(b"fake")
            with mock.patch.object(checker.shutil, "which", return_value=None):
                result = checker.run_checker(trace_path, video, 1500)
                self.assertFalse(result["ok"])
                missing_tools = {
                    err.get("tool")
                    for err in result["leak_errors"]
                    if err.get("type") == "missing_tool"
                }
                self.assertEqual(missing_tools, {"ffprobe", "ffmpeg"})
                out = io.StringIO()
                with redirect_stdout(out):
                    code = checker.main(
                        ["--trace", str(trace_path), "--video", str(video), "--json"]
                    )
                self.assertEqual(code, 1, out.getvalue())
                parsed = json.loads(out.getvalue())
                self.assertFalse(parsed["ok"])
                self.assertTrue(
                    any(
                        err.get("type") == "missing_tool"
                        for err in parsed["leak_errors"]
                    ),
                    parsed,
                )

    def test_synthetic_blink_fails(self):
        box = rect(100, 400, 300, 60)
        d1 = h("blinking-dialogue")
        records = []
        records.extend(frame(0, 1, [item(d1, box)]))
        records.extend(frame(16, 1, []))
        records.extend(frame(32, 1, [item(d1, box)]))
        result = checker.check_records(records)
        self.assertFalse(result["ok"])
        self.assertGreaterEqual(len(result["blink_events"]), 1)
        self.assertEqual(result["blink_events"][0]["translation_hash"], d1)
        self.assertEqual(
            result["blink_events"][0]["reason"],
            "translation_disappeared_then_returned",
        )
        with tempfile.TemporaryDirectory() as tmp:
            path = write_trace(tmp, records)
            out = io.StringIO()
            with redirect_stdout(out):
                code = checker.main(["--trace", str(path), "--json"])
            self.assertEqual(code, 1, out.getvalue())
            parsed = json.loads(out.getvalue())
            self.assertGreaterEqual(len(parsed["blink_events"]), 1)

    def test_synthetic_hidden_then_visible_blink_fails(self):
        box = rect(100, 400, 300, 60)
        d1 = h("hidden-blink-dialogue")
        records = []
        records.extend(frame(0, 1, [item(d1, box)]))
        records.extend(frame(16, 1, [item(d1, box)], visible=False))
        records.extend(frame(32, 1, [item(d1, box)]))
        result = checker.check_records(records)
        self.assertFalse(result["ok"])
        self.assertGreaterEqual(len(result["blink_events"]), 1)
        self.assertEqual(
            result["blink_events"][0]["reason"],
            "visible_false_between",
        )

    def test_synthetic_fragment_parent_evicted_fails(self):
        box = rect(100, 400, 140, 60)
        frag = h("fragment-evicted")
        records = [
            ocr_observed(
                10,
                1,
                [
                    {
                        "relation": "FragmentOf",
                        "slot_id": 7,
                        "source_hash": frag,
                        "rect": box,
                    }
                ],
            ),
            {
                "ts_ms": 20,
                "kind": "slot_evicted",
                "epoch": 1,
                "slot_id": 7,
                "group_id": None,
                "reason": "absence",
            },
        ]
        result = checker.check_records(records)
        self.assertFalse(result["ok"])
        self.assertGreaterEqual(len(result["fragment_events"]), 1)
        self.assertEqual(
            result["fragment_events"][0]["reason"], "parent_slot_evicted"
        )

    def test_later_scene_cut_eviction_after_dimmed_fragment_passes(self):
        box = rect(100, 400, 140, 60)
        frag = h("dimmed-fragment")
        records = [
            ocr_observed(
                10,
                1,
                [
                    {
                        "relation": "FragmentOf",
                        "slot_id": 7,
                        "source_hash": frag,
                        "rect": box,
                    }
                ],
            ),
            ocr_observed(5000, 1, [], block_count=0),
            ocr_observed(5100, 1, [], block_count=0),
            {
                "ts_ms": 5100,
                "kind": "slot_evicted",
                "epoch": 1,
                "slot_id": 7,
                "group_id": None,
                "reason": "absence",
            },
        ]
        result = checker.check_records(records)
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["fragment_events"], [])

    def test_synthetic_fragment_replaced_or_spawned_fails(self):
        box = rect(100, 400, 140, 60)
        frag = h("fragment-replaced")
        observation = ocr_observed(
            10,
            1,
            [
                {
                    "relation": "FragmentOf",
                    "slot_id": 7,
                    "source_hash": frag,
                    "rect": box,
                }
            ],
        )
        request_records = [
            observation,
            {
                "ts_ms": 20,
                "kind": "translation_requested",
                "epoch": 1,
                "slot_id": 7,
                "content_rev": 2,
                "source_hash": frag,
                "rect": box,
            },
        ]
        result = checker.check_records(request_records)
        self.assertFalse(result["ok"])
        self.assertGreaterEqual(len(result["fragment_events"]), 1)
        self.assertEqual(
            result["fragment_events"][0]["reason"],
            "fragment_translation_requested",
        )
        spawn_records = [
            observation,
            {
                "ts_ms": 20,
                "kind": "translation_requested",
                "epoch": 1,
                "slot_id": 8,
                "content_rev": 1,
                "source_hash": h("new-unrelated"),
                "rect": rect(120, 400, 140, 60),
            },
        ]
        spawn_result = checker.check_records(spawn_records)
        self.assertFalse(spawn_result["ok"])
        self.assertGreaterEqual(len(spawn_result["fragment_events"]), 1)
        self.assertEqual(
            spawn_result["fragment_events"][0]["reason"],
            "unrelated_slot_spawned_on_fragment_rect",
        )
        with tempfile.TemporaryDirectory() as tmp:
            path = write_trace(tmp, request_records)
            out = io.StringIO()
            with redirect_stdout(out):
                code = checker.main(["--trace", str(path), "--json"])
            self.assertEqual(code, 1, out.getvalue())
            parsed = json.loads(out.getvalue())
            self.assertGreaterEqual(len(parsed["fragment_events"]), 1)

    def test_raw_text_keys_rejected(self):
        box = rect(100, 400, 300, 60)
        d1 = h("privacy-dialogue")
        records = [
            {
                "ts_ms": 0,
                "kind": "plan_emitted",
                "epoch": 1,
                "visible": True,
                "paused": False,
                "hidden_for_occlusion": False,
                "occluding_count": 0,
                "items": [
                    {
                        "rect": box,
                        "translation_hash": d1,
                        "text": "こんにちは",
                        "translation": "Hello",
                    }
                ],
                "source": "raw source",
            }
        ]
        result = checker.check_records(records)
        self.assertFalse(result["ok"])
        self.assertGreaterEqual(len(result["leak_errors"]), 1)
        keys = {err.get("key") for err in result["leak_errors"]}
        self.assertIn("text", keys)
        self.assertIn("translation", keys)
        self.assertIn("source", keys)
        with tempfile.TemporaryDirectory() as tmp:
            path = write_trace(tmp, records)
            out = io.StringIO()
            with redirect_stdout(out):
                code = checker.main(["--trace", str(path), "--json"])
            self.assertEqual(code, 1, out.getvalue())
            parsed = json.loads(out.getvalue())
            self.assertGreaterEqual(len(parsed["leak_errors"]), 1)

    def test_missing_video_fails(self):
        records = clean_trace()
        with tempfile.TemporaryDirectory() as tmp:
            path = write_trace(tmp, records)
            missing = Path(tmp) / "missing.mp4"
            result = checker.run_checker(path, missing, 1500)
            self.assertFalse(result["ok"])
            self.assertTrue(
                any(err["type"] == "video_missing" for err in result["leak_errors"])
            )

    def test_wedged_overlay_alternating_plans_with_two_commits_fails(self):
        box = rect(100, 400, 300, 60)
        d1 = h("wedged-dialogue")
        records = [
            plan_emitted(0, 1, [item(d1, box)]),
            overlay_commit(0, 1, [item(d1, box)]),
            plan_emitted(16, 1, []),
            overlay_commit(16, 1, []),
        ]
        for index in range(2, 10):
            ts = index * 16
            items = [item(d1, box)] if index % 2 == 0 else []
            records.append(plan_emitted(ts, 1, items))
        self.assertEqual(
            sum(1 for rec in records if rec["kind"] == "plan_emitted"), 10
        )
        self.assertEqual(
            sum(1 for rec in records if rec["kind"] == "overlay_commit"), 2
        )
        self.assertEqual(records[-1]["items"], [])
        result = checker.check_records(records)
        self.assertFalse(result["ok"])
        self.assertTrue(
            any(err.get("type") == "overlay_wedged" for err in result["leak_errors"]),
            result,
        )

    def test_wedged_overlay_final_state_mismatch_fails(self):
        box = rect(100, 400, 300, 60)
        d1 = h("wedged-final")
        records = [
            plan_emitted(0, 1, [item(d1, box)]),
            overlay_commit(0, 1, [item(d1, box)]),
            plan_emitted(300, 1, []),
        ]
        result = checker.check_records(records)
        self.assertFalse(result["ok"])
        self.assertTrue(
            any(err.get("type") == "overlay_wedged" for err in result["leak_errors"]),
            result,
        )

    def test_min_overlay_commits_parameter_and_cli(self):
        box = rect(100, 400, 300, 60)
        d1 = h("min-commits")
        two_commits = []
        two_commits.extend(frame(0, 1, [item(d1, box)]))
        two_commits.extend(frame(16, 1, [item(d1, box)]))
        self.assertTrue(checker.check_records(two_commits)["ok"])
        self.assertTrue(checker.check_records(two_commits, min_overlay_commits=2)["ok"])
        failed = checker.check_records(two_commits, min_overlay_commits=10)
        self.assertFalse(failed["ok"])
        self.assertTrue(
            any(
                err.get("type") == "insufficient_overlay_commits"
                for err in failed["leak_errors"]
            ),
            failed,
        )
        ten_commits = clean_trace()
        passed = checker.check_records(ten_commits, min_overlay_commits=10)
        self.assertTrue(passed["ok"], passed)
        with tempfile.TemporaryDirectory() as tmp:
            path = write_trace(tmp, two_commits)
            self.assertFalse(
                checker.run_checker(path, None, 1500, 10)["ok"]
            )
            out = io.StringIO()
            with redirect_stdout(out):
                code = checker.main(
                    [
                        "--trace",
                        str(path),
                        "--json",
                        "--min-overlay-commits",
                        "10",
                    ]
                )
            self.assertEqual(code, 1, out.getvalue())
            parsed = json.loads(out.getvalue())
            self.assertTrue(
                any(
                    err.get("type") == "insufficient_overlay_commits"
                    for err in parsed["leak_errors"]
                ),
                parsed,
            )

    def test_interleaved_paused_plan_does_not_suppress_unpaused_blink(self):
        box = rect(100, 400, 300, 60)
        d1 = h("interleaved-blink")
        records = [
            plan_emitted(0, 1, [item(d1, box)]),
            overlay_commit(0, 1, [item(d1, box)]),
            plan_emitted(16, 1, []),
            plan_emitted(200, 1, [item(d1, box)], visible=False, paused=True),
            overlay_commit(16, 1, []),
            plan_emitted(32, 1, [item(d1, box)]),
            overlay_commit(32, 1, [item(d1, box)]),
            overlay_commit(200, 1, [], visible=False),
        ]
        result = checker.check_records(records)
        self.assertFalse(result["ok"])
        self.assertTrue(
            any(
                event["epoch"] == 1
                and event["translation_hash"] == d1
                and event["reason"] == "translation_disappeared_then_returned"
                for event in result["blink_events"]
            ),
            result,
        )

    def test_blink_uses_visible_matching_plan_at_commit_timestamp(self):
        box = rect(100, 400, 300, 60)
        d1 = h("same-ts-blink")
        records = [
            plan_emitted(0, 1, [item(d1, box)]),
            overlay_commit(0, 1, [item(d1, box)]),
            plan_emitted(16, 1, []),
            plan_emitted(16, 1, [], visible=False, paused=True),
            overlay_commit(16, 1, []),
            plan_emitted(32, 1, [item(d1, box)]),
            overlay_commit(32, 1, [item(d1, box)]),
        ]
        result = checker.check_records(records)
        self.assertEqual(len(result["blink_events"]), 1, result)
        self.assertEqual(result["blink_events"][0]["translation_hash"], d1)
        self.assertEqual(
            result["blink_events"][0]["reason"],
            "translation_disappeared_then_returned",
        )

    def test_out_of_order_ts_ms_records_sort_cleanly(self):
        records = clean_trace()
        groups = {}
        order = []
        for record in records:
            ts = record["ts_ms"]
            if ts not in groups:
                groups[ts] = []
                order.append(ts)
            groups[ts].append(record)
        reordered = []
        for ts in reversed(order):
            reordered.extend(groups[ts])
        result = checker.check_records(reordered)
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["blink_events"], [])
        self.assertEqual(result["fragment_events"], [])
        self.assertEqual(result["leak_errors"], [])

    def test_video_commit_frame_unstable_fails(self):
        records = clean_trace()
        with tempfile.TemporaryDirectory() as tmp:
            video = Path(tmp) / "clip.mp4"
            video.write_bytes(b"fake")
            with mock.patch.object(
                checker.shutil,
                "which",
                side_effect=lambda name: "/usr/bin/ffmpeg" if name == "ffmpeg" else None,
            ), mock.patch.object(
                checker,
                "_sample_commit_frame_diff",
                return_value={
                    "before_s": 0.0,
                    "after_s": 0.066,
                    "mean_abs_diff": 12.0,
                    "stable": False,
                },
            ):
                result = checker.check_records(records, video_path=video)
        self.assertFalse(result["ok"])
        self.assertTrue(
            any(
                err.get("type") == "commit_frame_unstable"
                for err in result["leak_errors"]
            ),
            result,
        )

    def test_video_timestamp_exceeding_duration_is_mismatch_not_wrapped(self):
        box = rect(100, 400, 300, 60)
        d1 = h("video-duration")
        records = [
            plan_emitted(0, 1, [item(d1, box)]),
            overlay_commit(0, 1, [item(d1, box)]),
            plan_emitted(5500, 1, [item(d1, box)]),
            overlay_commit(5500, 1, [item(d1, box)]),
        ]
        calls = []

        def fake_sample(ffmpeg, path, center_s, duration_s):
            calls.append((center_s, duration_s))
            return {
                "before_s": round(max(0.0, center_s - 0.033), 3),
                "after_s": round(center_s + 0.033, 3),
                "mean_abs_diff": 0.0,
                "stable": True,
            }

        probe = subprocess.CompletedProcess(
            args=[],
            returncode=0,
            stdout=json.dumps(
                {
                    "streams": [
                        {
                            "avg_frame_rate": "60/1",
                            "r_frame_rate": "60/1",
                            "width": 1280,
                            "height": 720,
                            "nb_frames": "60",
                            "duration": "1.0",
                        }
                    ],
                    "format": {"duration": "1.0"},
                }
            ),
        )
        with tempfile.TemporaryDirectory() as tmp:
            video = Path(tmp) / "clip.mp4"
            video.write_bytes(b"fake")
            with mock.patch.object(
                checker.shutil, "which", side_effect=lambda name: f"/usr/bin/{name}"
            ), mock.patch.object(
                checker.subprocess, "run", return_value=probe
            ), mock.patch.object(
                checker, "_sample_commit_frame_diff", side_effect=fake_sample
            ):
                result = checker.check_records(records, video_path=video)
        self.assertFalse(result["ok"])
        self.assertTrue(
            any(
                err.get("type") == "trace_video_duration_mismatch"
                for err in result["leak_errors"]
            ),
            result,
        )
        self.assertEqual([call[0] for call in calls], [0.0])

    def test_video_timestamp_near_duration_is_clamped(self):
        box = rect(100, 400, 300, 60)
        d1 = h("video-clamp")
        records = [
            plan_emitted(0, 1, [item(d1, box)]),
            overlay_commit(0, 1, [item(d1, box)]),
            plan_emitted(1500, 1, [item(d1, box)]),
            overlay_commit(1500, 1, [item(d1, box)]),
        ]
        calls = []

        def fake_sample(ffmpeg, path, center_s, duration_s):
            calls.append((center_s, duration_s))
            return {
                "before_s": round(max(0.0, center_s - 0.033), 3),
                "after_s": round(center_s + 0.033, 3),
                "mean_abs_diff": 0.0,
                "stable": True,
            }

        probe = subprocess.CompletedProcess(
            args=[],
            returncode=0,
            stdout=json.dumps(
                {
                    "streams": [
                        {
                            "avg_frame_rate": "60/1",
                            "r_frame_rate": "60/1",
                            "width": 1280,
                            "height": 720,
                            "nb_frames": "60",
                            "duration": "1.0",
                        }
                    ],
                    "format": {"duration": "1.0"},
                }
            ),
        )
        with tempfile.TemporaryDirectory() as tmp:
            video = Path(tmp) / "clip.mp4"
            video.write_bytes(b"fake")
            with mock.patch.object(
                checker.shutil, "which", side_effect=lambda name: f"/usr/bin/{name}"
            ), mock.patch.object(
                checker.subprocess, "run", return_value=probe
            ), mock.patch.object(
                checker, "_sample_commit_frame_diff", side_effect=fake_sample
            ):
                result = checker.check_records(records, video_path=video)
        self.assertTrue(result["ok"], result)
        self.assertEqual([call[0] for call in calls], [0.0, 0.966])

    def test_rapid_batch_plan_coalescing_followed_by_commit_passes(self):
        box_a = rect(100, 100, 120, 40)
        box_b = rect(100, 300, 140, 40)
        box_c = rect(100, 400, 400, 60)
        h1 = h("batch-1")
        h2 = h("batch-2")
        h3 = h("batch-3")
        records = [
            plan_emitted(100, 1, [item(h1, box_a)]),
            plan_emitted(100, 1, [item(h1, box_a), item(h2, box_b)]),
            plan_emitted(101, 1, [item(h1, box_a), item(h2, box_b), item(h3, box_c)]),
            overlay_commit(160, 1, [item(h1, box_a)], buffer_slot=0),
            overlay_commit(
                220,
                1,
                [item(h1, box_a), item(h2, box_b), item(h3, box_c)],
                buffer_slot=1,
            ),
        ]
        result = checker.check_records(records)
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["leak_errors"], [])

    def test_real_scene_engine_trace_from_rust_parses_cleanly(self):
        cargo = shutil.which("cargo")
        if not cargo:
            self.skipTest("cargo not available")
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "engine-trace.jsonl"
            env = dict(os.environ)
            env["WAYTRANS_TRACE_FIXTURE_OUT"] = str(fixture)
            proc = subprocess.run(
                [
                    cargo,
                    "test",
                    "-p",
                    "waytrans-core",
                    "--lib",
                    "trace::tests::engine_trace_jsonl_is_hash_only_and_parses_cleanly",
                    "--",
                    "--exact",
                ],
                cwd=REPO_ROOT,
                env=env,
                capture_output=True,
                text=True,
                timeout=300,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertTrue(fixture.is_file())
            raw = fixture.read_text(encoding="utf-8")
            for forbidden in (
                "こんにちは世界",
                "こんにちは",
                "Hello from the trace test",
            ):
                self.assertNotIn(forbidden, raw)
            result = checker.run_checker(fixture, allow_zero_commits=True)
            self.assertTrue(result["ok"], result)
            self.assertEqual(result["blink_events"], [])
            self.assertEqual(result["fragment_events"], [])
            self.assertEqual(result["leak_errors"], [])


if __name__ == "__main__":
    unittest.main()
