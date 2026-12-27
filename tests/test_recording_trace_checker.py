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
        result = checker.check_records(records)
        self.assertTrue(result["ok"], result)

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
            result = checker.run_checker(fixture)
            self.assertTrue(result["ok"], result)
            self.assertEqual(result["blink_events"], [])
            self.assertEqual(result["fragment_events"], [])
            self.assertEqual(result["leak_errors"], [])


if __name__ == "__main__":
    unittest.main()
