#!/usr/bin/env python3
"""Local/mock Telegram tests, plus optional E2E using an existing StreamForge binary."""

import argparse
import contextlib
from email import policy
from email.parser import BytesParser
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from e2e import Fixture, KEYS, Service, eventually, fixture_env

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "examples"))
from telegram_bot import Bot, BotError, CANCEL_UNCONFIRMED, Journal, configure, lock_state  # noqa: E402
from telegram_transport import (  # noqa: E402
    MIN_UPLOAD, MAX_UPLOAD, StreamForgeHTTP, TelegramHTTP, budget_summary, upload_spec,
)

OWNER = 54321
TOKEN = "12345:mock-token-only"
KEY = "fixture-key-only-for-local-test"
ID = "7f2ceaad-2d72-4a05-b555-8bb934bc0c96"
MEDIA = bytes(range(251)) * 777
FIXTURE_URL = "https://example.invalid/permitted.mp4"
TEST_BINARY = None
LEGACY_BINARY = False


def update(number, text, *, sender=OWNER, chat=OWNER, kind="private"):
    return {"update_id": number,
            "message": {"from": {"id": sender}, "chat": {"id": chat, "type": kind}, "text": text}}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def _respond(self, status, body=b"", content_type="application/json", headers=None, length=None):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body) if length is None else length))
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        with contextlib.suppress(OSError):
            self.wfile.write(body)

    def _json(self, value, status=200):
        self._respond(status, json.dumps(value).encode("utf-8"))

    def _telegram(self, method, raw):
        server = self.server
        server.telegram_auth_leak |= self.headers.get("X-API-Key") is not None
        if method in {"sendVideo", "sendDocument"}:
            message = BytesParser(policy=policy.default).parsebytes(
                b"Content-Type: " + self.headers["Content-Type"].encode("ascii") + b"\r\n\r\n" + raw
            )
            parts = {p.get_param("name", header="content-disposition"): p for p in message.iter_parts()}
            part = parts["video" if method == "sendVideo" else "document"]
            server.uploads.append((method, parts["chat_id"].get_content().strip(),
                                   part.get_filename(), part.get_payload(decode=True)))
            server.captions.append(parts["caption"].get_content().strip())
            mode = server.upload_mode
            if mode == "disconnect":
                with contextlib.suppress(OSError):
                    self.connection.shutdown(socket.SHUT_RDWR)
                return
            if mode == "throttle":
                server.upload_mode = "normal"
                self._json({"ok": False, "error_code": 429, "parameters": {"retry_after": 1}}, 429)
                return
            if mode == "video_format" and method == "sendVideo":
                return self._json({"ok": False, "error_code": 400,
                                   "description": "Bad Request: VIDEO_CONTENT_TYPE_INVALID"}, 400)
            if mode == "chat_error":
                return self._json({"ok": False, "error_code": 400,
                                   "description": "Bad Request: chat not found"}, 400)
            if mode == "ambiguous_response":
                return self._json({"ok": False, "error_code": 500,
                                   "description": "Bad Request: VIDEO_CONTENT_TYPE_INVALID"}, 500)
            if mode == "redirect":
                return self._respond(307, headers={"Location": server.origin + "/unexpected"})
            if mode == "hold":
                server.release_upload.wait(8)
            field = "video" if method == "sendVideo" and mode != "document_confirmed" else "document"
            return self._json({"ok": True, "result": {
                "message_id": 101, "chat": {"id": OWNER}, field: {"file_id": "local-fake"},
            }})
        body = json.loads(raw)
        if method == "getUpdates":
            items = [item for item in server.updates if item["update_id"] >= body["offset"]]
            if not items:
                time.sleep(0.06)
            return self._json({"ok": True, "result": items})
        if method == "sendMessage":
            server.messages.append(body)
            return self._json({"ok": True, "result": {"message_id": 100}})
        return self._json({"ok": False, "error_code": 404}, 404)

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        if self.path.startswith(f"/bot{TOKEN}/"):
            return self._telegram(self.path.rsplit("/", 1)[-1], raw)
        if self.path == "/unexpected":
            self.server.redirect_hits += 1
            return self._respond(404)
        if self.headers.get("X-API-Key") != KEY:
            return self._respond(401)
        if self.path == "/api/v1/jobs":
            server = self.server
            idem = self.headers.get("Idempotency-Key")
            body = json.loads(raw)
            self.server.enqueues.append((idem, body))
            status = 200 if idem in server.keys else 202
            if idem in server.bodies and server.bodies[idem] != body:
                return self._respond(409)
            server.keys.add(idem)
            server.bodies[idem] = body
            if server.drop_enqueue:
                server.drop_enqueue -= 1
                with contextlib.suppress(OSError):
                    self.connection.shutdown(socket.SHUT_RDWR)
                return
            return self._json({"id": ID, "state": "queued"}, status)
        if self.path == f"/api/v1/jobs/{ID}/cancel":
            self.server.remote_state = "cancelled"
            return self._json({"id": ID, "state": "cancelled"})
        return self._respond(404)

    def do_GET(self):
        server = self.server
        if self.path == "/unexpected":
            server.redirect_hits += 1
            return self._respond(404)
        if self.headers.get("X-API-Key") != KEY:
            return self._respond(401)
        if self.path == f"/api/v1/jobs/{ID}":
            artifact = {"id": "media", "name": "untrusted arbitrary name.mp4",
                        "bytes": server.metadata_size, "content_type": "video/mp4"}
            if server.verified:
                artifact["media"] = {"demuxer": "mov,mp4,m4a,3gp,3g2,mj2",
                                     "has_video": True, "has_audio": True,
                                     "video_codec": server.video_codec, "audio_codec": "aac"}
                artifact["media"].update(server.probe_dimensions)
            job = {"id": ID, "state": server.remote_state,
                   "selected_formats": server.selected_formats,
                   "artifacts": [artifact] if server.remote_state == "completed" else []}
            if server.quality_selection is not None:
                job["quality_selection"] = server.quality_selection
            return self._json(job)
        if self.path == f"/api/v1/jobs/{ID}/files/media":
            server.fetches += 1
            if server.fetch_mode == "redirect":
                return self._respond(302, headers={"Location": server.origin + "/unexpected"})
            if server.fetch_mode == "truncate":
                return self._respond(200, server.media[:50], "video/mp4", length=len(server.media))
            if server.fetch_mode == "length":
                return self._respond(200, server.media[:50], "video/mp4")
            return self._respond(200, server.media, "video/mp4")
        return self._respond(404)


class MockServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.origin = f"http://127.0.0.1:{self.server_port}"
        self.messages, self.uploads, self.enqueues, self.updates = [], [], [], []
        self.keys = set()
        self.bodies = {}
        self.captions = []
        self.selected_formats = []
        self.probe_dimensions = {}
        self.quality_selection = None
        self.remote_state = "completed"
        self.media = MEDIA
        self.metadata_size = len(self.media)
        self.verified = True
        self.video_codec = "h264"
        self.upload_mode = "normal"
        self.fetch_mode = "normal"
        self.fetches = self.redirect_hits = self.drop_enqueue = 0
        self.telegram_auth_leak = False
        self.release_upload = threading.Event()
        self.thread = threading.Thread(target=self.serve_forever)
        self.thread.start()

    def close(self):
        self.release_upload.set()
        self.shutdown()
        self.server_close()
        self.thread.join()


class FixtureIsolationTest(unittest.TestCase):
    def test_server_and_cli_receive_only_fixture_overrides(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve(strict=True)
            selected_tools = (root / "fixture-ffmpeg", root / "fixture-ffprobe")
            service = Service(root / "fixture-streamforge", root, SimpleNamespace(server_port=53001),
                              media_tools=selected_tools)
            poisoned = {
                "PATH": "fixture-path",
                "STREAMFORGE_DATA_DIR": str(root / "wrong-data"),
                "STREAMFORGE_BIND": "127.0.0.1:1",
                "STREAMFORGE_CONFIG": str(root / "wrong.toml"),
                "STREAMFORGE_API_KEY": "fixture-operator-key-not-for-tests",
                "STREAMFORGE_SERVER": "http://127.0.0.1:1",
                "STREAMFORGE_EGRESS": "proxy",
                "STREAMFORGE_HTTP_PROXY": "http://127.0.0.1:1",
                "STREAMFORGE_YOUTUBE_BACKEND": "external",
                "STREAMFORGE_FFMPEG": str(root / "wrong-ffmpeg"),
                "STREAMFORGE_FFPROBE": str(root / "wrong-ffprobe"),
                "streamforge_unknown_future_override": "fixture-poison",
                "TELEGRAM_BOT_TOKEN": "fixture-operator-token-not-for-tests",
            }
            with patch.dict(os.environ, poisoned, clear=True), patch("e2e.subprocess.Popen") as popen:
                popen.return_value.poll.return_value = None
                with patch.object(service, "call", return_value=(200, {}, {})):
                    try:
                        service.start()
                        self.assertEqual(popen.call_args.kwargs["env"], {
                            "PATH": "fixture-path",
                            "STREAMFORGE_FFMPEG": str(selected_tools[0]),
                            "STREAMFORGE_FFPROBE": str(selected_tools[1]),
                        })
                        self.assertEqual(popen.call_args.kwargs["cwd"], root)
                        self.assertEqual(service.cli_env(), {
                            "PATH": "fixture-path",
                            "STREAMFORGE_SERVER": service.base,
                            "STREAMFORGE_API_KEY": KEYS["alpha"],
                        })
                    finally:
                        service.stop()
            config = service.cfg.read_text(encoding="utf-8")
            self.assertIn("data_dir = " + json.dumps((root / "data").as_posix(), ensure_ascii=False), config)
            self.assertFalse((root / "wrong-data").exists())

    def test_bot_config_accepts_only_api_compatible_upload_limits(self):
        with tempfile.TemporaryDirectory() as home:
            self._assert_config_upload_limits(home)

    def _assert_config_upload_limits(self, home):
        env = {
            "TELEGRAM_BOT_TOKEN": TOKEN,
            "TELEGRAM_ALLOWED_USER_ID": str(OWNER),
            "STREAMFORGE_API_KEY": KEY,
            "HOME": home, "USERPROFILE": home, "LOCALAPPDATA": home,
        }
        for limit in (MIN_UPLOAD - 1, MIN_UPLOAD, MAX_UPLOAD, MAX_UPLOAD + 1):
            with self.subTest(limit=limit), patch.dict(
                os.environ, dict(env, TELEGRAM_UPLOAD_LIMIT_BYTES=str(limit)), clear=True
            ):
                if MIN_UPLOAD <= limit <= MAX_UPLOAD:
                    self.assertEqual(configure()[4], limit)
                else:
                    with self.assertRaisesRegex(BotError, "must be between"):
                        configure()

    def test_api_key_requires_server_length_and_visible_ascii(self):
        base = "http://127.0.0.1:1"
        for key in ("!" * 16, "~" * 256):
            self.assertEqual(StreamForgeHTTP(base, key).key, key)
        for key in (None, "x" * 15, "x" * 257, "x" * 15 + " ", "x" * 15 + "\n",
                    "x" * 15 + "\x7f", "x" * 15 + "\u00e9"):
            with self.assertRaisesRegex(ValueError, "valid STREAMFORGE_API_KEY"):
                StreamForgeHTTP(base, key)


class TelegramBotTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.server = MockServer()
        self.addCleanup(self.server.close)
        self.client = StreamForgeHTTP(self.server.origin, KEY)
        self.telegram = TelegramHTTP(TOKEN, origin=self.server.origin)
        self.open_journal()
        self.addCleanup(lambda: self.journal.close())

    def open_journal(self):
        self.journal = Journal(self.root / "state.sqlite3", "fixture")
        self.bot = Bot(self.client, self.telegram, self.journal, self.root, OWNER)

    def enqueue(self, number=1):
        self.bot.accept_updates([update(number, "/download " + FIXTURE_URL)])
        self.assertTrue(self.bot.execute_command())
        self.assertIsNotNone(self.journal.get(ID))

    def test_persisted_budget_must_match_api_bounds(self):
        command = ("/download", FIXTURE_URL)
        for limit in (True, "1024", MIN_UPLOAD - 1, MAX_UPLOAD + 1):
            with self.subTest(limit=limit):
                with self.assertRaisesRegex(ValueError, "upload limit"):
                    self.journal.accept(1, command, limit)
                with self.assertRaisesRegex(ValueError, "output budget"):
                    self.client.enqueue(FIXTURE_URL, "fixture-invalid", "mp4_budget", limit)
        self.assertEqual(self.journal.offset(), 0)
        self.assertEqual(self.server.enqueues, [])
        for number, limit in enumerate((MIN_UPLOAD, MAX_UPLOAD), 1):
            self.assertTrue(self.journal.accept(number, command, limit))
            row = self.journal.command()
            self.assertEqual(row["max_output_bytes"], limit)
            self.client.enqueue(FIXTURE_URL, f"fixture-budget-{number}", row["output"], row["max_output_bytes"])
            self.journal.finish_command(number)
        self.assertEqual(
            [body["max_output_bytes"] for _, body in self.server.enqueues],
            [MIN_UPLOAD, MAX_UPLOAD],
        )

    def test_owner_idempotency_persistence_and_multipart(self):
        bogus = [update(1, "/download " + FIXTURE_URL, sender=999),
                 update(2, "/download " + FIXTURE_URL, chat=999),
                 update(3, "/download " + FIXTURE_URL, kind="group")]
        legit = update(4, "/download " + FIXTURE_URL)
        self.assertTrue(self.bot.accept_updates(bogus + [legit]))
        self.assertEqual(self.journal.offset(), 5)
        # Simulate the enqueue having reached StreamForge before a crash.
        first_key = self.journal.idempotency(4)
        self.journal.begin_enqueue(4)
        self.client.enqueue(FIXTURE_URL, first_key, "mp4_budget", MAX_UPLOAD)
        self.journal.close()
        self.open_journal()
        self.assertTrue(self.bot.execute_command())
        self.bot.accept_updates([legit])
        self.assertFalse(self.bot.execute_command())
        self.assertEqual(self.server.enqueues, [(first_key, {"url": FIXTURE_URL, "output": "mp4", "max_output_bytes": MAX_UPLOAD})] * 2)
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "delivered")
        self.assertEqual(self.server.uploads,
                         [("sendVideo", str(OWNER), f"streamforge-{ID}.mp4", MEDIA)])
        self.assertFalse(self.server.telegram_auth_leak)
        self.assertEqual(self.server.fetches, 1)
        self.journal.close()
        self.open_journal()
        self.assertFalse(self.bot.deliver_one())

    def test_verified_1440p_vp9_mp4_is_sent_inline_without_changing_bytes(self):
        self.enqueue()
        self.server.video_codec = "vp9"
        self.server.probe_dimensions = {"width": 1440, "height": 2560}
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.server.uploads, [("sendVideo", str(OWNER), f"streamforge-{ID}.mp4", MEDIA)])
        self.assertIn("Verified video: 1440x2560 (1440p)", self.server.captions[-1])
        self.assertEqual(self.journal.get(ID)["state"], "delivered")

    def test_inline_eligibility_requires_verified_mp4_and_known_video_and_audio(self):
        media = {"demuxer": "mov,mp4,m4a,3gp,3g2,mj2", "has_video": True,
                 "video_codec": "vp9", "has_audio": True, "audio_codec": "aac"}
        artifact = {"name": "clip.mp4", "bytes": len(MEDIA), "content_type": "video/mp4", "media": media}
        for video_codec in ("h264", "vp9", "hevc", "av1"):
            with self.subTest(video_codec=video_codec):
                self.assertTrue(upload_spec(dict(artifact, media=dict(media, video_codec=video_codec)),
                                            MAX_UPLOAD)[3])
        self.assertTrue(upload_spec(dict(artifact, media=dict(media, audio_codec="opus")), MAX_UPLOAD)[3])
        self.assertTrue(upload_spec(dict(artifact, media=dict(media, has_audio=False, audio_codec=None)),
                                    MAX_UPLOAD)[3])
        for media_value in (None, dict(media, demuxer="matroska,webm"), dict(media, has_video=False),
                            dict(media, video_codec=[]), dict(media, video_codec="unknown"),
                            dict(media, audio_codec=None), dict(media, has_audio=None)):
            with self.subTest(media=media_value):
                self.assertFalse(upload_spec(dict(artifact, media=media_value), MAX_UPLOAD)[3])
        self.assertFalse(upload_spec(dict(artifact, name="clip.webm"), MAX_UPLOAD)[3])
        self.assertFalse(upload_spec(dict(artifact, content_type="application/octet-stream"),
                                     MAX_UPLOAD)[3])

    def test_definite_video_rejection_persists_document_only_fallback_across_restart(self):
        self.enqueue()
        self.server.video_codec = "vp9"
        self.server.upload_mode = "video_format"
        self.assertTrue(self.bot.deliver_one())
        row = self.journal.get(ID)
        self.assertEqual((row["state"], row["document_fallback"]), ("pending", 1))
        self.assertEqual([x[0] for x in self.server.uploads], ["sendVideo"])

        self.journal.close()
        self.open_journal()
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "delivered")
        self.assertEqual(self.server.uploads, [
            (method, str(OWNER), f"streamforge-{ID}.mp4", MEDIA) for method in ("sendVideo", "sendDocument")
        ])
        self.assertEqual(self.server.fetches, 2)
        self.assertIn("without re-encoding", self.server.captions[-1])
        self.assertFalse(self.bot.deliver_one())

    def test_definite_document_rate_limit_keeps_fallback_method(self):
        self.enqueue()
        self.server.upload_mode = "video_format"
        self.assertTrue(self.bot.deliver_one())
        self.server.upload_mode = "throttle"
        self.assertTrue(self.bot.deliver_one())
        row = self.journal.get(ID)
        self.assertEqual((row["state"], row["document_fallback"]), ("pending", 1))
        self.journal.transition(ID, "pending", "pending")
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "delivered")
        self.assertEqual([x[0] for x in self.server.uploads], ["sendVideo", "sendDocument", "sendDocument"])

    def test_ambiguous_document_fallback_is_not_resent_after_restart(self):
        self.enqueue()
        self.server.upload_mode = "video_format"
        self.assertTrue(self.bot.deliver_one())
        self.server.upload_mode = "disconnect"
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "uncertain")
        self.journal.close()
        self.open_journal()
        self.assertFalse(self.bot.deliver_one())
        self.assertEqual([x[0] for x in self.server.uploads], ["sendVideo", "sendDocument"])

    def test_confirmed_document_from_send_video_is_delivered_not_duplicated(self):
        self.enqueue()
        self.server.video_codec = "vp9"
        self.server.upload_mode = "document_confirmed"
        self.assertTrue(self.bot.deliver_one())
        self.assertFalse(self.bot.deliver_one())
        row = self.journal.get(ID)
        self.assertEqual((row["state"], row["document_fallback"]), ("delivered", 0))
        self.assertIn("Telegram message #101.", row["note"])
        self.assertIn("returned the video upload as a file", row["note"])
        self.assertEqual([x[0] for x in self.server.uploads], ["sendVideo"])

    def test_unrelated_or_ambiguous_upload_errors_do_not_fall_back(self):
        self.enqueue()
        self.server.upload_mode = "chat_error"
        self.assertTrue(self.bot.deliver_one())
        row = self.journal.get(ID)
        self.assertEqual((row["state"], row["document_fallback"]), ("rejected", 0))
        self.assertNotIn("chat not found", row["note"])
        self.assertFalse(self.bot.deliver_one())
        self.bot.accept_updates([update(2, f"/get {ID}")])
        self.assertTrue(self.bot.execute_command())
        self.server.upload_mode = "ambiguous_response"
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "uncertain")
        self.assertFalse(self.bot.deliver_one())
        self.assertEqual([x[0] for x in self.server.uploads], ["sendVideo", "sendVideo"])

    def test_fallback_requires_real_matching_400_and_exact_video_rejection(self):
        payload = {"ok": False, "error_code": 400,
                   "description": "Bad Request: VIDEO_CONTENT_TYPE_INVALID"}
        self.assertTrue(TelegramHTTP._rejected(payload, 400, method="sendVideo").video_format_rejected)
        for status, method, response in (
            (None, "sendVideo", payload), (500, "sendVideo", payload),
            (400, "sendDocument", payload), (400, "sendVideo", dict(payload, ok=True)),
            (400, "sendVideo", dict(payload, error_code="400")),
            (400, "sendVideo", dict(payload, description=None)),
            (400, "sendVideo", dict(payload, description="Bad Request: file is too big")),
            (400, "sendVideo", dict(payload, description=payload["description"] + " see a link")),
            (403, "sendVideo", dict(payload, error_code=403)),
        ):
            with self.subTest(status=status, method=method, response=response):
                self.assertFalse(TelegramHTTP._rejected(response, status, method=method).video_format_rejected)

    def test_existing_jobs_schema_is_migrated_without_resending_incomplete_upload(self):
        self.enqueue()
        self.assertTrue(self.journal.transition(ID, "pending", "sending", upload=True))
        self.journal.close()
        with contextlib.closing(sqlite3.connect(self.root / "state.sqlite3")) as db, db:
            db.execute("ALTER TABLE jobs RENAME TO staged_jobs")
            db.execute("""
                CREATE TABLE jobs (
                    id TEXT PRIMARY KEY, state TEXT NOT NULL, note TEXT NOT NULL,
                    born REAL NOT NULL, due REAL NOT NULL, failures INTEGER NOT NULL, uploads INTEGER NOT NULL
                )
            """)
            db.execute("INSERT INTO jobs SELECT id,state,note,born,due,failures,uploads FROM staged_jobs")
            db.execute("DROP TABLE staged_jobs")
        self.open_journal()
        row = self.journal.get(ID)
        self.assertEqual((row["state"], row["document_fallback"]), ("uncertain", 0))
        self.assertFalse(self.bot.deliver_one())
        self.assertFalse(self.server.uploads)

    def test_ambiguous_upload_is_not_resent_but_explicit_get_works(self):
        self.enqueue()
        self.server.upload_mode = "disconnect"
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "uncertain")
        self.journal.close()
        self.open_journal()
        self.assertFalse(self.bot.deliver_one())
        self.server.upload_mode = "normal"
        self.server.verified = False
        self.bot.accept_updates([update(2, f"/get {ID}")])
        self.assertTrue(self.bot.execute_command())
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "delivered")
        self.assertEqual([x[0] for x in self.server.uploads], ["sendVideo", "sendDocument"])

    def test_crash_after_upload_started_is_not_resent(self):
        self.enqueue()
        self.assertTrue(self.journal.transition(ID, "pending", "sending", upload=True))
        self.journal.close()
        self.open_journal()
        self.assertEqual(self.journal.get(ID)["state"], "uncertain")
        self.assertFalse(self.bot.deliver_one())
        self.assertFalse(self.server.uploads)

    def test_confirmed_429_can_be_retried(self):
        self.enqueue()
        self.server.upload_mode = "throttle"
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "pending")
        self.assertFalse(self.bot.deliver_one())
        self.journal.transition(ID, "pending", "pending")
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "delivered")
        self.assertEqual(len(self.server.uploads), 2)

    def test_oversize_never_fetches(self):
        self.enqueue()
        self.server.metadata_size = 49_000_001
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "oversize")
        self.assertEqual(self.server.fetches, 0)
        self.assertFalse(self.server.uploads)
        self.assertIn("above the bot's", self.server.messages[-1]["text"])

    def test_redirect_is_not_followed_on_either_hop(self):
        self.enqueue()
        self.server.fetch_mode = "redirect"
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "paused")
        self.assertEqual(self.server.redirect_hits, 0)
        self.assertFalse(self.server.uploads)
        self.bot.accept_updates([update(2, f"/get {ID}")])
        self.assertTrue(self.bot.execute_command())
        self.server.fetch_mode = "normal"
        self.server.upload_mode = "redirect"
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "uncertain")
        self.assertEqual(self.server.redirect_hits, 0)

    def test_truncated_or_mismatched_response_cannot_reach_telegram(self):
        self.enqueue()
        self.server.fetch_mode = "truncate"
        before = set(self.root.iterdir())
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "pending")
        self.assertEqual(self.journal.get(ID)["failures"], 1)
        self.journal.transition(ID, "pending", "pending")
        self.server.fetch_mode = "length"
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "rejected")
        self.assertEqual(set(self.root.iterdir()), before)
        self.assertFalse(self.server.uploads)

    def test_cancel_stops_pending_delivery(self):
        self.enqueue()
        self.server.remote_state = "running"
        self.bot.accept_updates([update(2, f"/cancel {ID}")])
        self.assertTrue(self.bot.execute_command())
        self.assertEqual(self.server.remote_state, "cancelled")
        self.assertEqual(self.journal.get(ID)["state"], "cancelled")
        self.assertFalse(self.bot.deliver_one())
        self.assertFalse(self.server.uploads)

    def test_status_works_during_upload(self):
        self.server.upload_mode = "hold"
        self.server.updates.append(update(1, "/download " + FIXTURE_URL))
        running = threading.Thread(target=self.bot.run)
        running.start()
        try:
            eventually(lambda: self.server.uploads, timeout=6)
            self.server.updates.append(update(2, f"/status {ID}"))
            eventually(lambda: any("delivery sending" in m["text"] for m in self.server.messages), timeout=6)
        finally:
            self.server.release_upload.set()
            self.bot.stop.set()
            running.join(10)
        self.assertFalse(running.is_alive())
        self.assertEqual(self.journal.get(ID)["state"], "delivered")

    def test_uncertain_enqueue_is_recovered_with_original_key(self):
        self.server.drop_enqueue = 3
        self.bot.accept_updates([update(1, "/download " + FIXTURE_URL)])
        for _ in range(3):
            self.assertTrue(self.bot.execute_command())
            self.assertTrue(self.journal.submissions())
            self.assertFalse(self.bot.execute_command())
            self.journal.defer_enqueue(1)
        self.assertEqual(len(self.server.keys), 1)
        self.journal.close()
        self.open_journal()
        self.assertTrue(self.bot.execute_command())
        self.assertEqual(len(self.server.enqueues), 4)
        self.assertTrue(all(body == {"url": FIXTURE_URL, "output": "mp4", "max_output_bytes": MAX_UPLOAD}
                            for _, body in self.server.enqueues))
        self.assertEqual(len(self.server.keys), 1)
        self.assertFalse(self.journal.submissions())
        self.assertTrue(self.bot.deliver_one())
        self.assertEqual(self.journal.get(ID)["state"], "delivered")

    def test_pause_resume_reuses_key_and_rejects_duplicate_url(self):
        self.server.drop_enqueue = 1
        self.bot.accept_updates([update(1, "/download " + FIXTURE_URL)])
        self.assertTrue(self.bot.execute_command())
        self.journal.defer_enqueue(1, paused=True)
        self.bot.accept_updates([update(2, "/download " + FIXTURE_URL), update(3, "/resume 1")])
        self.assertTrue(self.bot.execute_command())
        self.assertIn("already awaits", self.server.messages[-1]["text"])
        self.assertTrue(self.bot.execute_command())
        self.assertTrue(self.bot.execute_command())
        self.assertEqual(len(self.server.enqueues), 2)
        self.assertEqual(len(self.server.keys), 1)
        self.assertFalse(self.bot.execute_command())

    def test_explicit_delivery_retry_command_is_consumed_atomically(self):
        self.enqueue()
        self.server.upload_mode = "disconnect"
        self.assertTrue(self.bot.deliver_one())
        self.bot.accept_updates([update(2, f"/get {ID}")])
        self.assertTrue(self.journal.retry_delivery(ID, 2))
        # Crash between applying the command and sending its confirmation.
        self.journal.close()
        self.open_journal()
        self.assertFalse(self.bot.execute_command())
        self.assertTrue(self.bot.deliver_one())
        self.assertFalse(self.bot.deliver_one())
        self.assertEqual(len(self.server.uploads), 2)

    def test_locally_recorded_cancel_is_replayed_after_restart(self):
        self.enqueue()
        self.server.remote_state = "running"
        self.bot.accept_updates([update(2, f"/cancel {ID}")])
        self.assertTrue(self.journal.transition(ID, "pending", "cancelled", CANCEL_UNCONFIRMED))
        self.journal.close()
        self.open_journal()
        self.assertTrue(self.bot.execute_command())
        self.assertEqual(self.server.remote_state, "cancelled")
        self.assertFalse(self.bot.deliver_one())

    def test_legacy_journal_migration_replays_exact_request_body(self):
        # Recreate the pre-upgrade commands table, including an intent already
        # accepted by StreamForge and a second never-submitted legacy intent.
        attempted, unsent = 5, 6
        second_url = "https://example.invalid/another-permitted.mp4"
        key1 = self.journal.idempotency(attempted)
        key2 = self.journal.idempotency(unsent)
        self.client.enqueue(FIXTURE_URL, key1)  # legacy transport body
        self.journal.close()
        with contextlib.closing(sqlite3.connect(self.root / "state.sqlite3")) as db, db:
            db.execute("DROP TABLE commands")
            db.execute("""
                CREATE TABLE commands (
                    update_id INTEGER PRIMARY KEY, kind TEXT NOT NULL,
                    arg TEXT NOT NULL, born REAL NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0, due REAL NOT NULL DEFAULT 0,
                    paused INTEGER NOT NULL DEFAULT 0, deadline REAL NOT NULL DEFAULT 0
                )
            """)
            db.execute("INSERT INTO commands(update_id,kind,arg,born,attempts) VALUES (?, ?, ?, ?, ?)",
                       (attempted, "/download", FIXTURE_URL, time.time(), 1))
            db.execute("INSERT INTO commands(update_id,kind,arg,born) VALUES (?, ?, ?, ?)",
                       (unsent, "/download", second_url, time.time()))
            db.execute("UPDATE bot SET offset=?, touched=?", (7, time.time()))
        self.open_journal()
        self.assertEqual(self.journal.command()["output"], "legacy")
        self.assertTrue(self.bot.execute_command())
        self.assertTrue(self.bot.execute_command())
        self.assertEqual(self.server.enqueues, [
            (key1, {"url": FIXTURE_URL}), (key1, {"url": FIXTURE_URL}),
            (key2, {"url": second_url}),
        ])
        self.bot.accept_updates([update(7, "/download " + FIXTURE_URL)])
        self.assertEqual(self.journal.command()["output"], "mp4_budget")
        self.assertEqual(self.journal.command()["max_output_bytes"], MAX_UPLOAD)
        # A newly accepted intent also keeps its policy on a restart before POST.
        self.journal.close()
        self.open_journal()
        self.assertEqual(self.journal.command()["output"], "mp4_budget")
        self.assertEqual(self.journal.command()["max_output_bytes"], MAX_UPLOAD)
        self.assertTrue(self.bot.execute_command())
        self.assertEqual(self.server.enqueues[-1][1],
                         {"url": FIXTURE_URL, "output": "mp4", "max_output_bytes": MAX_UPLOAD})
        self.assertEqual(len(self.server.keys), 3)

    def test_existing_mp4_only_paused_intent_replays_without_budget(self):
        number = 5
        original_key = self.journal.idempotency(number)
        self.client.enqueue(FIXTURE_URL, original_key, "mp4")
        self.journal.close()
        with contextlib.closing(sqlite3.connect(self.root / "state.sqlite3")) as db, db:
            db.execute("DROP TABLE commands")
            db.execute("""
                CREATE TABLE commands (
                    update_id INTEGER PRIMARY KEY, kind TEXT NOT NULL,
                    arg TEXT NOT NULL, born REAL NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0, due REAL NOT NULL DEFAULT 0,
                    paused INTEGER NOT NULL DEFAULT 0, deadline REAL NOT NULL DEFAULT 0,
                    output TEXT NOT NULL DEFAULT 'legacy'
                )
            """)
            db.execute("""
                INSERT INTO commands(update_id,kind,arg,born,attempts,paused,output)
                VALUES (?, ?, ?, ?, 1, 1, 'mp4')
            """, (number, "/download", FIXTURE_URL, time.time()))
            db.execute("UPDATE bot SET offset=?, touched=?", (6, time.time()))
        self.open_journal()
        self.assertIsNone(self.journal.command())
        self.bot.accept_updates([update(6, "/resume 5")])
        self.assertTrue(self.bot.execute_command())
        row = self.journal.command()
        self.assertEqual(row["output"], "mp4")
        self.assertIsNone(row["max_output_bytes"])
        self.assertTrue(self.bot.execute_command())
        self.assertEqual(self.server.enqueues,
                         [(original_key, {"url": FIXTURE_URL, "output": "mp4"})] * 2)
        self.assertEqual(len(self.server.keys), 1)

    def test_new_budget_persisted_at_acceptance_and_reused_after_setting_change(self):
        original_limit = 15_500_000
        self.bot.limit = original_limit
        self.server.drop_enqueue = 1
        self.bot.accept_updates([update(1, "/download " + FIXTURE_URL)])
        self.assertEqual(self.journal.command()["max_output_bytes"], original_limit)
        self.journal.close()
        self.open_journal()
        # Change the current upload limit even before this intent's first POST.
        self.bot.limit = 9_000_000
        self.assertTrue(self.bot.execute_command())
        self.assertEqual(len(self.server.keys), 1)
        self.journal.defer_enqueue(1)
        self.journal.close()
        self.open_journal()
        self.bot.limit = 8_000_000
        self.assertTrue(self.bot.execute_command())
        old_body = {"url": FIXTURE_URL, "output": "mp4", "max_output_bytes": original_limit}
        key = self.server.enqueues[0][0]
        self.assertEqual(self.server.enqueues, [(key, old_body), (key, old_body)])
        self.assertEqual(len(self.server.keys), 1)
        new_url = "https://example.invalid/new-permitted.mp4"
        self.bot.accept_updates([update(2, "/download " + new_url)])
        self.assertTrue(self.bot.execute_command())
        self.assertEqual(self.server.enqueues[-1][1],
                         {"url": new_url, "output": "mp4", "max_output_bytes": 8_000_000})

    def test_quality_budget_status_and_caption_explain_estimate(self):
        self.enqueue()
        self.server.selected_formats = [{"has_video": True, "width": 1920, "height": 1080}]
        self.server.quality_selection = {
            "selected_resolution": 1080, "highest_compatible_resolution": 2160,
            "max_output_bytes": MAX_UPLOAD, "reason": "size_limit",
        }
        self.bot.accept_updates([update(2, f"/status {ID}")])
        self.assertTrue(self.bot.execute_command())
        message = self.server.messages[-1]["text"]
        self.assertIn("Selected 1080p instead of the highest compatible 2160p", message)
        self.assertIn("estimated not to fit", message)
        self.assertIn("49,000,000 bytes", message)
        self.assertTrue(self.bot.deliver_one())
        self.assertIn("estimated not to fit", self.server.captions[-1])
        self.assertIn(f"{len(MEDIA):,} bytes", self.server.captions[-1])

    def test_unknown_size_budget_reason_is_not_an_oversize_claim(self):
        self.enqueue()
        self.server.quality_selection = {
            "selected_resolution": 720, "highest_compatible_resolution": 1440,
            "max_output_bytes": 35_000_000, "reason": "unknown_size",
        }
        self.bot.accept_updates([update(2, f"/status {ID}")])
        self.assertTrue(self.bot.execute_command())
        message = self.server.messages[-1]["text"]
        self.assertIn("size could not be estimated safely", message)
        self.assertNotIn("estimated not to fit", message)
        self.assertTrue(self.bot.deliver_one())
        self.assertIn("size could not be estimated safely", self.server.captions[-1])
        self.assertNotIn("estimated not to fit", self.server.captions[-1])

    def test_malformed_budget_metadata_is_ignored(self):
        valid = {"selected_resolution": 720, "highest_compatible_resolution": 1440,
                 "max_output_bytes": MAX_UPLOAD, "reason": "size_limit"}
        variants = [None, [], {}, dict(valid, selected_resolution=True), dict(valid, selected_resolution=1440),
                    dict(valid, highest_compatible_resolution=-1), dict(valid, max_output_bytes=0),
                    dict(valid, max_output_bytes=2**64), dict(valid, max_output_bytes="49000000"),
                    dict(valid, reason="https://private.invalid"), dict(valid, reason=["size_limit"])]
        for metadata in variants:
            self.assertEqual(budget_summary({"quality_selection": metadata}), "")
        self.enqueue()
        self.server.quality_selection = dict(valid, reason="https://private.invalid")
        self.assertTrue(self.bot.deliver_one())
        caption = self.server.captions[-1]
        self.assertNotIn("output budget", caption)
        self.assertNotIn("private.invalid", caption)

    def test_quality_status_and_caption_distinguish_selected_from_verified(self):
        self.enqueue()
        self.server.selected_formats = [
            {"has_video": True, "has_audio": False, "width": 1080, "height": 1920, "bytes": 20_000_000},
            {"has_video": False, "has_audio": True, "bytes": 2_000_000},
        ]
        self.server.remote_state = "running"
        self.bot.accept_updates([update(2, f"/status {ID}")])
        self.assertTrue(self.bot.execute_command())
        text = self.server.messages[-1]["text"]
        self.assertIn("Selected source video: 1080x1920 (1080p)", text)
        self.assertIn("Reported source size: 22.00 MB", text)
        self.assertIn("before mux, not final", text)
        self.server.remote_state = "completed"
        self.assertTrue(self.bot.deliver_one())
        caption = self.server.captions[-1]
        self.assertIn("Selected source video: 1080x1920 (1080p)", caption)
        self.assertIn(f"{len(MEDIA):,} bytes", caption)
        self.assertNotIn("Verified video:", caption)
        self.assertNotIn("Reported source size", caption)
        self.bot.accept_updates([update(3, f"/status {ID}")])
        self.assertTrue(self.bot.execute_command())
        text = self.server.messages[-1]["text"]
        self.assertEqual(text.count("Selected source video:"), 1)
        self.assertIn("Telegram message #", text)

    def test_optional_probe_dimensions_override_selected_quality(self):
        self.enqueue()
        self.server.selected_formats = [{"has_video": True, "width": 1920, "height": 1080}]
        self.server.probe_dimensions = {"width": 1280, "height": 720}
        self.assertTrue(self.bot.deliver_one())
        self.assertIn("Verified video: 1280x720 (720p)", self.server.captions[-1])
        self.assertNotIn("1920x1080", self.server.captions[-1])
        self.assertEqual(self.server.uploads[-1][0], "sendVideo")

    def test_malformed_dimensions_cannot_inject_caption(self):
        self.enqueue()
        self.server.selected_formats = [{"has_video": True, "width": "https://private.invalid", "height": True,
                                         "bytes": "bad"}]
        self.server.probe_dimensions = {"width": False, "height": -1}
        self.assertTrue(self.bot.deliver_one())
        self.assertNotIn("private.invalid", self.server.captions[-1])
        self.assertNotIn("video:", self.server.captions[-1])
        self.assertIn(f"{len(MEDIA):,} bytes", self.server.captions[-1])

    def test_state_directory_cannot_be_used_twice(self):
        with lock_state(self.root):
            with self.assertRaises(RuntimeError):
                with lock_state(self.root):
                    self.fail("obtained a second lock")



def media_tool(name):
    candidate = ROOT / ".tools" / "ffmpeg" / (name + (".exe" if os.name == "nt" else ""))
    value = os.environ.get("STREAMFORGE_" + name.upper())
    resolved = shutil.which(value or (str(candidate) if candidate.is_file() else name))
    if not resolved:
        raise RuntimeError(f"{name} is required for the optional local E2E.")
    return Path(resolved).resolve(strict=True)


class RealStreamForgeTest(unittest.TestCase):
    def test_verified_synthetic_portrait_vp9_mp4_upload_preserves_exact_bytes(self):
        if TEST_BINARY is None:
            self.skipTest("pass --binary to use the local FFmpeg media tools")
        ffmpeg, ffprobe = media_tool("ffmpeg"), media_tool("ffprobe")
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "silent-vp9.mp4"
            subprocess.run([
                str(ffmpeg), "-nostdin", "-v", "error", "-f", "lavfi",
                "-i", "color=c=black:s=1440x2560:r=60", "-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono",
                "-t", "0.15", "-c:v", "libvpx-vp9", "-deadline", "realtime", "-cpu-used", "8",
                "-threads", "2", "-b:v", "200k", "-c:a", "aac", str(source),
            ], env=fixture_env(), timeout=30, check=True)
            data = source.read_bytes()
            probe = subprocess.run([
                str(ffprobe), "-v", "error", "-show_entries", "stream=codec_type,codec_name,width,height",
                "-of", "json", str(source),
            ], env=fixture_env(), capture_output=True, check=True, timeout=15)
            streams = {stream["codec_type"]: stream for stream in json.loads(probe.stdout)["streams"]}
            self.assertEqual((streams["video"]["codec_name"], streams["audio"]["codec_name"]), ("vp9", "aac"))
            self.assertEqual((streams["video"]["width"], streams["video"]["height"]), (1440, 2560))
            server = MockServer()
            db = Journal(root / "state.sqlite3", "verified-vp9-fixture")
            try:
                server.media, server.metadata_size = data, len(data)
                server.video_codec = streams["video"]["codec_name"]
                server.probe_dimensions = {key: streams["video"][key] for key in ("width", "height")}
                bot = Bot(StreamForgeHTTP(server.origin, KEY), TelegramHTTP(TOKEN, origin=server.origin),
                          db, root, OWNER)
                bot.accept_updates([update(1, "/download " + FIXTURE_URL)])
                self.assertTrue(bot.execute_command())
                self.assertTrue(bot.deliver_one())
                self.assertEqual(db.get(ID)["state"], "delivered")
                self.assertEqual(server.uploads, [("sendVideo", str(OWNER), f"streamforge-{ID}.mp4", data)])
                self.assertIn("1440x2560 (1440p)", server.captions[-1])
                received = root / "received-vp9.mp4"
                received.write_bytes(server.uploads[0][3])
                subprocess.run([
                    str(ffmpeg), "-nostdin", "-v", "error", "-xerror", "-i", str(received),
                    "-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-",
                ], env=fixture_env(), timeout=15, check=True)
                print(f"Local VP9 preview test: 1440x2560, sendVideo, {len(data)} identical bytes, MP4 decoded.")
            finally:
                db.close()
                server.close()

    def test_existing_binary_to_mock_telegram(self):
        if TEST_BINARY is None:
            self.skipTest("pass --binary to exercise the existing StreamForge binary")
        ffmpeg, ffprobe = media_tool("ffmpeg"), media_tool("ffprobe")
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "silent.mp4"
            subprocess.run([
                str(ffmpeg), "-nostdin", "-v", "error", "-f", "lavfi",
                "-i", "testsrc2=size=128x72:rate=15", "-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono",
                "-t", "1.1", "-threads", "2", "-c:v", "libx264", "-c:a", "aac", str(source),
            ], env=fixture_env(), timeout=20, check=True)
            fixture = Fixture(root)
            serving = threading.Thread(target=fixture.serve_forever)
            serving.start()
            service = Service(TEST_BINARY, root, fixture, media_tools=(ffmpeg, ffprobe))
            telegram = MockServer()
            db = Journal(root / "state.sqlite3", "real-local-e2e")
            bot = Bot(StreamForgeHTTP(service.base, KEYS["alpha"]),
                      TelegramHTTP(TOKEN, origin=telegram.origin), db, root, OWNER)
            try:
                service.start()
                request = update(1, f"/download {service.origin}/media/silent.mp4")
                if LEGACY_BINARY:
                    # Compatibility test for a pre-budget executable: the
                    # isolated journal contains a previously accepted MP4-only intent.
                    bot.accept_updates([request])
                    with db.lock, db.db:
                        db.db.execute("UPDATE commands SET output='mp4', max_output_bytes=NULL WHERE update_id=1")
                else:
                    telegram.updates.append(request)
                bot_thread = threading.Thread(target=bot.run)
                bot_thread.start()
                try:
                    record = eventually(lambda: db.recent()[0] if db.recent() else None, timeout=10)
                    identifier = record["id"]
                    eventually(lambda: db.get(identifier)["state"] == "delivered", timeout=25)
                finally:
                    bot.stop.set()
                    bot_thread.join(10)
                self.assertFalse(bot_thread.is_alive())
                self.assertEqual(service.job(identifier)["state"], "completed")
                self.assertEqual(len(telegram.uploads), 1)
                method, chat, filename, data = telegram.uploads[0]
                self.assertIn(method, {"sendVideo", "sendDocument"})
                self.assertEqual(chat, str(OWNER))
                self.assertEqual(filename, f"streamforge-{identifier}.mp4")
                self.assertEqual(data, service.artifacts(identifier))
                self.assertFalse(telegram.telegram_auth_leak)
                received = root / "received.mp4"
                received.write_bytes(data)
                probe = subprocess.run([
                    str(ffprobe), "-v", "error", "-show_entries", "stream=codec_type,codec_name",
                    "-of", "json", str(received),
                ], env=fixture_env(), capture_output=True, check=True, timeout=15)
                codecs = {(stream["codec_type"], stream["codec_name"])
                          for stream in json.loads(probe.stdout)["streams"]}
                self.assertEqual(codecs, {("video", "h264"), ("audio", "aac")})
                subprocess.run([
                    str(ffmpeg), "-nostdin", "-hide_banner", "-v", "error", "-xerror",
                    "-i", str(received), "-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-",
                ], env=fixture_env(), timeout=15, check=True)
                policy = "legacy MP4-only intent" if LEGACY_BINARY else "budgeted MP4 intent"
                print(f"Local Telegram E2E: {policy}, {method}, {len(data)} bytes, MP4 decoded.")
            finally:
                db.close()
                telegram.close()
                service.stop()
                fixture.shutdown()
                fixture.server_close()
                serving.join()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="already-built StreamForge binary, optional")
    parser.add_argument("--legacy-binary", action="store_true",
                        help="exercise a persisted MP4-only intent against a pre-budget binary")
    args, unittest_args = parser.parse_known_args()
    if args.legacy_binary and not args.binary:
        parser.error("--legacy-binary requires --binary")
    TEST_BINARY = args.binary.resolve(strict=True) if args.binary else None
    LEGACY_BINARY = args.legacy_binary
    unittest.main(argv=[sys.argv[0], *unittest_args])
