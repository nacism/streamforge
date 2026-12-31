#!/usr/bin/env python3
"""Exercise the actual service and CLI against authorized local synthetic inputs."""
import argparse
from collections import Counter
import contextlib
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import mimetypes
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import threading
import time
from urllib.error import HTTPError, URLError
from urllib.request import ProxyHandler, Request, build_opener

KEYS = {
    "alpha": "fixture-alpha-not-a-production-key",
    "beta": "fixture-beta-not-a-production-key",
    "admin": "fixture-admin-not-a-production-key",
}
DATA = bytes((x * 19 ^ (x >> 7)) & 255 for x in range(768 * 1024 + 11))
ETAG = '"streamforge-synthetic-v1"'
CHUNK = 64 * 1024


class Fixture(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, path):
        super().__init__(("127.0.0.1", 0), Handler)
        self.path = path
        self.lock = threading.Lock()
        self.range_requests = Counter()
        self.active = self.peak = 0
        self.resume_gate = threading.Event()
        self.cancel_gate = threading.Event()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        path = self.path.partition("?")[0]
        if path == "/redirect.bin":
            self.send_response(302)
            self.send_header("Location", "http://127.0.0.1:1/private")
            self.end_headers()
            return
        if path in {"/range.bin", "/resume.bin", "/cancel.bin", "/serial.bin", "/changed.bin", "/retry.bin"}:
            body, content_type = DATA, "application/octet-stream"
        elif path.startswith("/media/"):
            filename = path.removeprefix("/media/")
            if "/" in filename or ".." in filename:
                self.send_error(404)
                return
            target = self.server.path / filename
            if not target.is_file():
                self.send_error(404)
                return
            body = target.read_bytes()
            content_type = {
                ".mpeg": "video/mpeg",
                ".m4a": "audio/mp4",
            }.get(target.suffix) or mimetypes.guess_type(target.name)[0] or "application/octet-stream"
        else:
            self.send_error(404)
            return
        ranged = re.fullmatch(r"bytes=(\d+)-(\d+)", self.headers.get("Range", ""))
        marker = self.headers.get("If-Range")
        if ranged and path != "/serial.bin" and (marker is None or marker == ETAG):
            start, end = map(int, ranged.groups())
            if not 0 <= start <= end < len(body):
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{len(body)}")
                self.end_headers()
                return
            with self.server.lock:
                key = (path, start, end)
                self.server.range_requests[key] += 1
                hits = self.server.range_requests[key]
                if end > start:
                    self.server.active += 1
                    self.server.peak = max(self.server.peak, self.server.active)
            try:
                if path == "/retry.bin" and start == CHUNK and hits == 1:
                    self.send_response(503)
                    self.end_headers()
                    return
                if path == "/resume.bin" and start >= 3 * CHUNK:
                    self.server.resume_gate.wait(20)
                if path == "/cancel.bin" and end > start:
                    self.server.cancel_gate.wait(20)
                if path == "/range.bin" and end > start:
                    time.sleep(0.06)
                etag = '"changed-etag"' if path == "/changed.bin" and end > start else ETAG
                self.send_response(206)
                self.send_header("ETag", etag)
                self.send_header("Content-Range", f"bytes {start}-{end}/{len(body)}")
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(end + 1 - start))
                self.end_headers()
                self.wfile.write(body[start:end + 1])
            except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                pass
            finally:
                if end > start:
                    with self.server.lock:
                        self.server.active -= 1
            return
        self.send_response(200)
        self.send_header("ETag", ETAG)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Content-Type", content_type)
        self.end_headers()
        with contextlib.suppress(BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            self.wfile.write(body)


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def eventually(fn, timeout=30):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        result = fn()
        if result:
            return result
        time.sleep(0.06)
    raise AssertionError("timed out waiting for expected state")


def fixture_env():
    """Never let an operator's StreamForge or Telegram settings reach a test child."""
    return {
        name: os.environ[name]
        for name in os.environ
        if not name.upper().startswith(("STREAMFORGE_", "TELEGRAM_"))
    }


def resolve_media_tools():
    tools = []
    for name in ("ffmpeg", "ffprobe"):
        path = shutil.which(os.environ.get("STREAMFORGE_" + name.upper(), name))
        if not path:
            raise RuntimeError(f"{name} is required for media E2E; use --skip-media for transport-only validation")
        tools.append(Path(path).resolve(strict=True))
    return tuple(tools)


class Service:
    def __init__(self, binary, root, fixture, ttl=90, rate=60_000, *, media_tools=None):
        self.binary, self.root = binary, root.resolve(strict=True)
        self.media_tools = media_tools
        self.base = f"http://127.0.0.1:{free_port()}"
        self.origin = f"http://127.0.0.1:{fixture.server_port}"
        self.cfg = self.root / "e2e.toml"
        data_dir = json.dumps((self.root / "data").as_posix(), ensure_ascii=False)
        self.cfg.write_text(f"""
bind = "{self.base.removeprefix('http://')}"
data_dir = {data_dir}

[api_keys]
alpha = "{KEYS['alpha']}"
beta = "{KEYS['beta']}"
admin = "{KEYS['admin']}"

[network]
loopback_fixture_origin = "{self.origin}"
read_timeout_seconds = 20

[limits]
workers = 3
per_tenant_running = 2
range_chunk_bytes = {CHUNK}
max_artifact_bytes = 8388608
max_storage_bytes = 536870912
rate_per_minute = {rate}
result_ttl_seconds = {ttl}
cleanup_interval_seconds = 1
""", encoding="utf-8")
        self.process = None
        self.log = None
        self.opener = build_opener(ProxyHandler({}))

    def start(self):
        self.log = (self.root / "server.log").open("ab")
        env = fixture_env()
        if self.media_tools is not None:
            ffmpeg, ffprobe = self.media_tools
            env.update(STREAMFORGE_FFMPEG=str(ffmpeg), STREAMFORGE_FFPROBE=str(ffprobe))
        self.process = subprocess.Popen(
            [str(self.binary), "--config", str(self.cfg), "serve"],
            cwd=self.root, env=env, stdout=self.log, stderr=subprocess.STDOUT,
        )
        def ready():
            if self.process.poll() is not None:
                raise RuntimeError(f"server exited: {self.process.returncode}")
            try:
                return self.call("/readyz", key=None)[0] == 200
            except (OSError, URLError):
                return False
        eventually(ready, timeout=20)

    def cli_env(self):
        return {
            **fixture_env(),
            "STREAMFORGE_SERVER": self.base,
            "STREAMFORGE_API_KEY": KEYS["alpha"],
        }

    def stop(self, crash=False):
        if self.process is None:
            return
        if self.process.poll() is None:
            if crash or os.name == "nt":
                self.process.kill()
            else:
                self.process.send_signal(signal.SIGTERM)
            try:
                self.process.wait(timeout=12)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=10)
                raise
        self.process = None
        self.log.close()

    def call(self, endpoint, body=None, *, key="alpha", headers=None, method=None, read=None):
        h = dict(headers or {})
        if key is not None:
            h["x-api-key"] = KEYS[key]
        payload = None
        if body is not None:
            payload = json.dumps(body).encode()
            h["Content-Type"] = "application/json"
        request = Request(self.base + endpoint, data=payload, headers=h, method=method)
        try:
            response = self.opener.open(request, timeout=6)
        except HTTPError as exc:
            response = exc
        with response:
            data = response.read() if read is None else response.read(read)
            if read is None and response.headers.get("Content-Type", "").startswith("application/json"):
                data = json.loads(data)
            return response.status, data, response.headers

    def enqueue(self, path, key="alpha", **options):
        status, job, _ = self.call("/api/v1/jobs", {"url": self.origin + path, **options}, key=key)
        assert status == 202, (status, job)
        return job["id"]

    def job(self, job_id, key="alpha"):
        status, job, _ = self.call(f"/api/v1/jobs/{job_id}", key=key)
        assert status == 200, (status, job)
        return job

    def await_state(self, job_id, state="completed", key="alpha"):
        def try_state():
            job = self.job(job_id, key=key)
            if job["state"] == state:
                return job
            if job["state"] in {"completed", "failed", "cancelled", "expired"}:
                raise AssertionError(job)
            return None
        return eventually(try_state, timeout=40)

    def artifacts(self, job_id, key="alpha"):
        status, body, _ = self.call(f"/api/v1/jobs/{job_id}/files/media", key=key)
        assert status == 200, (status, body)
        return body


def make_media(root, ffmpeg):
    root.mkdir()
    def ff(*args):
        subprocess.run([ffmpeg, "-nostdin", "-v", "error", *args],
                       cwd=root, env=fixture_env(), check=True, timeout=25)
    ff("-f", "lavfi", "-i", "testsrc2=size=128x72:rate=15", "-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono",
       "-t", "2.3", "-c:v", "libx264", "-threads", "2", "-g", "15", "-sc_threshold", "0", "-c:a", "aac", "silent.mp4")
    ff("-i", "silent.mp4", "-c", "copy", "-f", "hls", "-hls_time", "1", "-hls_playlist_type", "vod",
       "-hls_segment_filename", "hls-%02d.ts", "playlist.m3u8")
    ff("-i", "silent.mp4", "-c", "copy", "-f", "dash", "-seg_duration", "1", "-use_timeline", "1",
       "-use_template", "1", "-init_seg_name", "dash-init-$RepresentationID$.mp4", "-media_seg_name",
       "dash-part-$RepresentationID$-$Number%05d$.m4s", "playlist.mpd")
    shutil.copyfile(root / "silent.mp4", root / "mislabeled.m4a")
    ff("-i", "silent.mp4", "-c:v", "mpeg2video", "-c:a", "mp2", "-f", "mpeg", "synthetic.mpeg")
    playlist = root / "playlist.m3u8"
    source = playlist.read_text(encoding="utf-8")
    (root / "sequence.m3u8").write_text(source.replace("#EXTM3U\n", "#EXTM3U\n#EXT-X-DISCONTINUITY-SEQUENCE:0\n", 1), encoding="utf-8")


def process_media(svc, media_root, ffprobe):
    for source, output, ext, audio, transcode in [
        ("/media/playlist.m3u8", "mp4", "mp4", False, False),
        ("/media/sequence.m3u8", "mp4", "mp4", False, False),
        ("/media/playlist.mpd", "mkv", "mkv", False, False),
        ("/media/silent.mp4", "mp3", "mp3", True, True),
        ("/media/mislabeled.m4a", "original", "mka", True, False),
        ("/media/synthetic.mpeg", "original", "mka", True, False),
    ]:
        ident = svc.enqueue(source, output=output, audio_only=audio, transcode=transcode)
        job = svc.await_state(ident)
        artifact = job["artifacts"][0]
        assert artifact["name"] == f"media.{ext}"
        target = media_root / f"result.{ext}"
        target.write_bytes(svc.artifacts(ident))
        probed = json.loads(subprocess.check_output([ffprobe, "-v", "error", "-show_entries",
            "stream=codec_type:format=duration", "-of", "json", str(target)], env=fixture_env(), timeout=15))
        kinds = {s["codec_type"] for s in probed["streams"]}
        assert kinds == ({"audio"} if audio else {"audio", "video"}), probed
        assert float(probed["format"]["duration"]) > 1.8
    status, extracted, _ = svc.call("/api/v1/extract", {"url": svc.origin + "/media/synthetic.mpeg"})
    assert status == 200 and extracted["formats"][0]["container"] == "mpeg", extracted
    mpeg = svc.enqueue("/media/synthetic.mpeg")
    job = svc.await_state(mpeg)
    assert job["artifacts"][0]["content_type"] == "video/mpeg"
    assert svc.artifacts(mpeg) == (media_root / "synthetic.mpeg").read_bytes()
    print("ok: HLS (including discontinuity sequence), DASH mux, explicit MP3, verified audio-only and MPEG MIME")


def test_main(binary, root, skip_media):
    fixture_root = root / "fixtures"
    media_tools = None if skip_media else resolve_media_tools()
    if media_tools:
        make_media(fixture_root, media_tools[0])
    fixture = Fixture(fixture_root)
    thread = threading.Thread(target=fixture.serve_forever, daemon=True)
    thread.start()
    svc = Service(binary, root, fixture, media_tools=media_tools)
    try:
        svc.start()
        assert svc.call("/healthz", key=None)[0] == 200
        assert "/api/v1/jobs" in svc.call("/openapi.json", key=None)[1]["paths"]
        assert svc.call("/docs/", key=None)[0] == 200
        assert svc.call("/api/v1/jobs", key=None)[0] == 401
        assert svc.call("/metrics")[0] == 403
        assert b"streamforge_jobs" in svc.call("/metrics", key="admin")[1]
        assert svc.call("/api/v1/extract", {"url": "http://127.0.0.1:2/no"})[0] == 403
        assert svc.call("/api/v1/extract", {"url": svc.origin + "/redirect.bin"})[0] == 403
        assert svc.call("/api/v1/extract", {"url": "file:///example"})[0] == 400
        print("ok: API auth, scoped metrics, OpenAPI/Swagger and outbound destination policy")

        req = {"url": svc.origin + "/range.bin"}
        headers = {"Idempotency-Key": "first-unique-fixture"}
        code, created, location = svc.call("/api/v1/jobs", req, headers=headers)
        assert code == 202 and created["id"] in location["Location"]
        code, replay, _ = svc.call("/api/v1/jobs", req, headers=headers)
        assert code == 200 and replay["id"] == created["id"]
        assert svc.call("/api/v1/jobs", {**req, "priority": 1}, headers=headers)[0] == 409
        job_id = created["id"]
        job_url = f"/api/v1/jobs/{job_id}"
        for suffix, method in [("", "GET"), ("/events", "GET"), ("/files/media", "GET"), ("/cancel", "POST")]:
            assert svc.call(job_url + suffix, key="beta", method=method)[0] == 404
        assert all(j["id"] != job_id for j in svc.call("/api/v1/jobs", key="beta")[1])
        assert b"event: snapshot" in svc.call(job_url + "/events", read=24)[1]
        assert svc.await_state(job_id)["progress"]["downloaded_bytes"] == len(DATA)
        assert hashlib.sha256(svc.artifacts(job_id)).digest() == hashlib.sha256(DATA).digest()
        status, partial, response_headers = svc.call(job_url + "/files/media", headers={"Range": "bytes=17-24"})
        assert (status, partial) == (206, DATA[17:25])
        assert response_headers["Content-Range"] == f"bytes 17-24/{len(DATA)}"
        assert svc.call(job_url + "/files/media", headers={"Range": "bytes=9999999-"})[0] == 416
        assert fixture.peak > 1, fixture.peak
        print("ok: range concurrency, byte integrity, file serving, SSE, idempotency and tenant isolation")

        tasks = [svc.enqueue("/serial.bin"), svc.enqueue("/retry.bin", key="beta"), svc.enqueue("/changed.bin")]
        for ident, key in zip(tasks, ["alpha", "beta", "alpha"]):
            svc.await_state(ident, key=key)
            assert svc.artifacts(ident, key=key) == DATA
        assert fixture.range_requests[("/retry.bin", CHUNK, 2 * CHUNK - 1)] >= 2
        print("ok: ignored range, upstream retry, resource-change fallback")

        cancel = svc.enqueue("/cancel.bin")
        svc.await_state(cancel, "running")
        assert svc.call(f"/api/v1/jobs/{cancel}/cancel", method="POST")[0] == 200
        svc.await_state(cancel, "cancelled")
        fixture.cancel_gate.set()
        print("ok: cancellation stops running transfer")

        resumed = svc.enqueue("/resume.bin")
        folder = root / "data" / "jobs" / resumed / "work" / "source-0" / "ranges"
        checkpoints = eventually(lambda: sorted(folder.glob("*.part")) if len(list(folder.glob("*.part"))) >= 3 else None)
        recorded = [int(p.stem) for p in checkpoints]
        svc.stop(crash=True)
        fixture.resume_gate.set()
        svc.start()
        svc.await_state(resumed)
        assert svc.artifacts(resumed) == DATA
        for index in recorded:
            start = index * CHUNK
            end = min(start + CHUNK, len(DATA)) - 1
            assert fixture.range_requests[("/resume.bin", start, end)] == 1, (index, fixture.range_requests)
        print(f"ok: crash/restart reused {len(recorded)} verified range checkpoints")

        env = svc.cli_env()
        result = subprocess.check_output([binary, "extract", svc.origin + "/range.bin"],
                                         cwd=root, env=env, timeout=15)
        assert json.loads(result)["formats"][0]["id"] == "direct"
        download = root / "cli-output.bin"
        subprocess.run([binary, "fetch", job_id, "--out", str(download)],
                       cwd=root, env=env, check=True, timeout=15)
        assert download.read_bytes() == DATA
        if media_tools:
            process_media(svc, fixture_root, media_tools[1])
        print("ok: standalone CLI and artifact file integrity")
    except Exception:
        if (root / "server.log").exists():
            print((root / "server.log").read_text(encoding="utf-8", errors="replace")[-14000:])
        raise
    finally:
        fixture.resume_gate.set()
        fixture.cancel_gate.set()
        try:
            svc.stop()
        finally:
            fixture.shutdown()
            fixture.server_close()
            thread.join(timeout=3)


def test_ttl_and_rate(binary, root):
    root.mkdir()
    fixture = Fixture(root)
    thread = threading.Thread(target=fixture.serve_forever, daemon=True)
    thread.start()
    svc = Service(binary, root, fixture, ttl=2)
    try:
        svc.start()
        ident = svc.enqueue("/serial.bin")
        svc.await_state(ident)
        eventually(lambda: svc.job(ident)["state"] == "expired", timeout=10)
        assert svc.call(f"/api/v1/jobs/{ident}/files/media")[0] == 404
        eventually(lambda: not (root / "data" / "jobs" / ident).exists(), timeout=10)
        print("ok: expiration removes result bytes and denies further downloads")
    finally:
        svc.stop()
    svc = Service(binary, root, fixture, rate=2)
    try:
        svc.start()
        assert svc.call("/api/v1/jobs")[0] == 200
        assert svc.call("/api/v1/jobs")[0] == 200
        assert svc.call("/api/v1/jobs")[0] == 429
        assert svc.call("/api/v1/jobs", key="beta")[0] == 200
        print("ok: per-tenant rate limit")
    finally:
        svc.stop()
        fixture.shutdown()
        fixture.server_close()
        thread.join(timeout=3)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/streamforge.exe" if os.name == "nt" else "target/debug/streamforge"))
    parser.add_argument("--skip-media", action="store_true")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="streamforge-e2e-") as directory:
        root = Path(directory).resolve(strict=True)
        test_main(binary, root, args.skip_media)
        test_ttl_and_rate(binary, root / "ttl")
