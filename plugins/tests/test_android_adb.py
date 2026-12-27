"""Unit tests for the opt-in android_adb.py muxpilot plugin (mocks adb)."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples"))

import android_adb  # noqa: E402

SAMPLE_XML = """<?xml version='1.0' encoding='UTF-8'?>
<hierarchy rotation="0">
  <node text="" content-desc="" resource-id="" clickable="false" bounds="[0,0][1080,2400]">
    <node text="Settings" content-desc="" resource-id="com.android.settings:id/title" clickable="false" bounds="[40,100][400,180]" />
    <node text="Send" content-desc="Send message" resource-id="com.example:id/send_btn" clickable="true" bounds="[800,2000][1000,2200]" />
  </node>
</hierarchy>
"""

MUTATED_XML = SAMPLE_XML.replace("Send message", "Delete account")


class TestAndroidAdbPlugin(unittest.TestCase):
    def test_parse_ui_tree_folds_empty_containers_and_computes_centers(self) -> None:
        nodes = android_adb.parse_ui_tree(SAMPLE_XML)
        self.assertEqual(len(nodes), 2)
        self.assertEqual(nodes[0]["text"], "Settings")
        self.assertEqual(nodes[0]["id"], "title")
        self.assertEqual(nodes[0]["center"], [220, 140])
        self.assertTrue(nodes[1]["clickable"])
        self.assertEqual(nodes[1]["center"], [900, 2100])

    def test_open_app_rejects_shell_injection(self) -> None:
        with self.assertRaises(ValueError):
            android_adb.open_app({"package": "com.foo; rm -rf /"})
        with self.assertRaises(ValueError):
            android_adb.open_app({"package": "-bad"})

    def test_keyevent_validates_allow_pattern(self) -> None:
        with self.assertRaises(ValueError):
            android_adb.keyevent({"code": "HOME;id"})
        with patch.object(android_adb, "_run_adb", return_value="") as mock_adb:
            res = android_adb.keyevent({"code": "KEYCODE_HOME"})
            self.assertEqual(res["keyevent"], "KEYCODE_HOME")
            mock_adb.assert_called_once_with(["shell", "input", "keyevent", "KEYCODE_HOME"])

    def test_type_text_escapes_spaces_and_shell_chars(self) -> None:
        with patch.object(android_adb, "_run_adb", return_value="") as mock_adb:
            android_adb.type_text({"text": "hello $world & friends"})
            mock_adb.assert_called_once_with(
                ["shell", "input", "text", "hello%s\\$world%s\\&%sfriends"]
            )
        with self.assertRaises(ValueError):
            android_adb.type_text({"text": "bad\nnewline"})

    def test_tap_locked_enforces_sha256_digest(self) -> None:
        calls: list[list[str]] = []

        def fake_adb_clean(args: list[str], timeout: int = 10) -> str:
            calls.append(args)
            if args[:3] == ["shell", "uiautomator", "dump"]:
                return f"UI hierchary dumped to: {args[3]}"
            if args[:2] == ["shell", "cat"] and args[2].startswith("/data/local/tmp/mp_ui_"):
                return SAMPLE_XML
            return ""

        with patch.object(android_adb, "_run_adb", side_effect=fake_adb_clean):
            inspected = android_adb.ui_inspect({})
            digest = inspected["digest"]
            res = android_adb.tap_locked({"x": 900, "y": 2100, "digest": digest})
            self.assertEqual(res["tapped"], [900, 2100])
            self.assertIn(["shell", "input", "tap", "900", "2100"], calls)

        calls.clear()

        def fake_adb_mutated(args: list[str], timeout: int = 10) -> str:
            calls.append(args)
            if args[:3] == ["shell", "uiautomator", "dump"]:
                return f"UI hierchary dumped to: {args[3]}"
            if args[:2] == ["shell", "cat"] and args[2].startswith("/data/local/tmp/mp_ui_"):
                return MUTATED_XML
            return ""

        with patch.object(android_adb, "_run_adb", side_effect=fake_adb_mutated):
            with self.assertRaisesRegex(RuntimeError, "ui digest mismatch"):
                android_adb.tap_locked({"x": 900, "y": 2100, "digest": digest})
            self.assertNotIn(["shell", "input", "tap", "900", "2100"], calls)

        # MP-016: dump ERROR must fail closed instead of reusing stale XML.
        def fake_adb_error(args: list[str], timeout: int = 10) -> str:
            if args[:3] == ["shell", "uiautomator", "dump"]:
                return "ERROR: could not get idle state."
            return SAMPLE_XML

        with patch.object(android_adb, "_run_adb", side_effect=fake_adb_error):
            with self.assertRaisesRegex(RuntimeError, "uiautomator dump failed"):
                android_adb.tap_locked({"x": 900, "y": 2100, "digest": digest})


if __name__ == "__main__":
    unittest.main()
