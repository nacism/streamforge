"""Bounded HTTP transport for the private StreamForge Telegram example."""

import json
import re
import time
from http.client import HTTPException
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import ProxyHandler, Request, build_opener
from uuid import UUID, uuid4

from python_client import NoRedirect


CHUNK = 64 * 1024
MAX_JSON = 1024 * 1024
MIN_UPLOAD = 1_024
MAX_UPLOAD = 49_000_000
VIDEO_FALLBACK_CAPTION = "Telegram rejected the video format. Sent the original file without re-encoding."
# Only explicit rejection of video bytes, never access, size, or generic request failures.
# Telegram's messages.sendMedia documents the content-type and media-file error identifiers.
_VIDEO_FORMAT_ERRORS = frozenset({
    "video_content_type_invalid", "video_file_invalid", "media_file_invalid",
    "failed to process video", "unsupported video codec", "unsupported video format",
    "the video's content type is invalid", "the specified video file is invalid",
    "the specified media file is invalid",
})


class RequestIssue(Exception):
    """Only locally defined details; never include a response, URL, or credentials."""

    def __init__(self, source, status=None, retry_after=None, rejected=False, *, video_format_rejected=False):
        super().__init__(f"{source} request failed" + (f" (HTTP {status})" if status else ""))
        self.source = source
        self.status = status
        self.retry_after = retry_after
        self.rejected = rejected
        self.video_format_rejected = video_format_rejected

    @property
    def transient(self):
        return self.status is None or self.status in {408, 429} or 500 <= self.status <= 599


class InvalidArtifact(Exception):
    pass


class OversizeArtifact(InvalidArtifact):
    pass


def job_id(value):
    if not isinstance(value, str) or len(value) != 36:
        raise ValueError("Invalid job UUID")
    return str(UUID(value))


def media_artifact(job):
    """Only the main media artifact, not sidecars."""
    artifacts = job.get("artifacts")
    if not isinstance(artifacts, list):
        return None
    return next((entry for entry in artifacts if isinstance(entry, dict)
                 and entry.get("id") == "media"), None)


def _dimension(value):
    return value if type(value) is int and 1 <= value <= 32768 else None


def _dimensions(video):
    width, height = _dimension(video.get("width")), _dimension(video.get("height"))
    if width and height:
        short_edge = min(width, height)
        quality = f" ({short_edge}p)" if short_edge in {144, 240, 360, 480, 720, 1080, 1440, 2160, 4320} else ""
        return f"{width}x{height}{quality}"
    if height:
        return f"{height} px high"
    if width:
        return f"{width} px wide"
    return None


def _size(value):
    return value if type(value) is int and 0 < value <= 2**64 - 1 else None


def _size_text(size):
    return f"{size / 1_000_000:.2f} MB ({size:,} bytes)"


def budget_summary(job):
    """Explain a server-reported selection constraint without echoing arbitrary text."""
    metadata = job.get("quality_selection")
    if not isinstance(metadata, dict):
        return ""
    chosen = _dimension(metadata.get("selected_resolution"))
    highest = _dimension(metadata.get("highest_compatible_resolution"))
    budget = _size(metadata.get("max_output_bytes"))
    reason = metadata.get("reason")
    if not chosen or not highest or chosen >= highest or not budget:
        return ""
    if reason == "size_limit":
        why = "the highest-resolution candidates were estimated not to fit"
    elif reason == "unknown_size":
        why = "a higher-resolution candidate's size could not be estimated safely for"
    else:
        return ""
    return (f"Selected {chosen}p instead of the highest compatible {highest}p: "
            f"{why} the {_size_text(budget)} output budget.")


def media_summary(job):
    """Display actual artifact size and explicitly qualified video dimensions.

    Selected formats describe the input, not a post-mux probe. Treat their
    reported byte counts as provisional; never use them as the upload guard.
    """
    if not isinstance(job, dict):
        return ""
    artifact = media_artifact(job)
    media = artifact.get("media") if artifact else None
    selected = job.get("selected_formats")
    formats = [entry for entry in selected if isinstance(entry, dict)] if isinstance(selected, list) else []
    # The API supports at most one video representation in a job.
    videos = [entry for entry in formats if entry.get("has_video") is True]
    probe = _dimensions(media) if isinstance(media, dict) and media.get("has_video") is True else None
    explicitly_audio = isinstance(media, dict) and media.get("has_video") is False
    source = _dimensions(videos[0]) if len(videos) == 1 and not explicitly_audio else None
    labels = []
    if probe:
        labels.append(f"Verified video: {probe}")
    elif source:
        labels.append(f"Selected source video: {source}")
    size = _size(artifact.get("bytes")) if artifact else None
    if size:
        labels.append(f"File: {_size_text(size)}")
    elif not artifact and formats and len(formats) == len(selected):
        sizes = [_size(entry.get("bytes")) for entry in formats]
        if all(sizes):
            labels.append(f"Reported source size: {_size_text(sum(sizes))} (before mux, not final)")
    explanation = budget_summary(job)
    if explanation:
        labels.append(explanation)
    return "\n".join(labels)


def upload_spec(artifact, limit):
    size = artifact.get("bytes")
    if type(size) is not int or size <= 0:
        raise InvalidArtifact("StreamForge returned an invalid file size.")
    if size > limit:
        raise OversizeArtifact(
            f"File is {size:,} bytes, above the bot's {limit:,}-byte limit. "
            "Download it locally using StreamForge fetch and the job ID."
        )
    content_type = artifact.get("content_type")
    if not isinstance(content_type, str) or not re.fullmatch(r"[a-z0-9.+-]+/[a-z0-9.+-]+", content_type):
        content_type = "application/octet-stream"
    name = artifact.get("name")
    suffix = re.search(r"\.([a-zA-Z0-9]{1,8})\Z", name) if isinstance(name, str) else None
    ext = suffix[1].lower() if suffix else "bin"
    media = artifact.get("media")
    demuxer = media.get("demuxer") if isinstance(media, dict) else None
    # Match the verified container and track codecs, not just .mp4. Non-H.264
    # MP4 is a best-effort inline upload; playback support depends on Telegram.
    video = (
        ext == "mp4" and content_type == "video/mp4" and isinstance(demuxer, str)
        and any(name in ("mov", "mp4") for name in demuxer.split(","))
        and media.get("has_video") is True and media.get("video_codec") in ("h264", "hevc", "vp9", "av1")
        and (media.get("has_audio") is False
             or (media.get("has_audio") is True and media.get("audio_codec") in ("aac", "opus", "mp3")))
    )
    return size, content_type, ext, video


def checked_origin(base):
    parsed = urlsplit(base)
    if (
        not parsed.hostname or parsed.username is not None or parsed.password is not None
        or parsed.path not in ("", "/") or parsed.query or parsed.fragment
        or any(ord(char) < 33 for char in base)
        or parsed.scheme not in ("http", "https")
        or (parsed.scheme == "http" and parsed.hostname not in ("127.0.0.1", "::1", "localhost"))
        or parsed.port == 0
    ):
        raise ValueError("Use an HTTPS origin or an HTTP loopback origin without credentials")
    return base.rstrip("/")


def _timed_read(response, maximum, seconds):
    chunks = bytearray()
    deadline = time.monotonic() + seconds
    while len(chunks) <= maximum and time.monotonic() < deadline:
        chunk = response.read1(min(CHUNK, maximum + 1 - len(chunks)))
        if not chunk:
            return bytes(chunks)
        chunks.extend(chunk)
    raise ValueError("Response exceeded a read limit")


def _json_response(response):
    payload = json.loads(_timed_read(response, MAX_JSON, 15))
    if not isinstance(payload, dict):
        raise ValueError("Invalid response shape")
    return payload


def _retry_after(value):
    if isinstance(value, str) and re.fullmatch(r"\d{1,8}", value):
        value = int(value)
    return value if type(value) is int and value >= 0 else None


class StreamForgeHTTP:
    def __init__(self, origin, key):
        self.base = checked_origin(origin) + "/api/v1/"
        if not isinstance(key, str) or not re.fullmatch(r"[\x21-\x7e]{16,256}", key):
            raise ValueError("Set a valid STREAMFORGE_API_KEY")
        self.key = key
        self.opener = build_opener(ProxyHandler({}), NoRedirect())

    def _open(self, path, *, method, body=None, idem=None):
        headers = {"X-API-Key": self.key}
        if body is not None:
            headers["Content-Type"] = "application/json"
        if idem is not None:
            headers["Idempotency-Key"] = idem
        request = Request(self.base + path, data=body, headers=headers, method=method)
        try:
            return self.opener.open(request, timeout=12)
        except HTTPError as exc:
            with exc:
                raise RequestIssue("StreamForge", exc.code, _retry_after(exc.headers.get("Retry-After"))) from None
        except (OSError, HTTPException, ValueError):
            raise RequestIssue("StreamForge") from None

    def _json(self, path, *, method="GET", body=None, idem=None):
        try:
            data = json.dumps(body).encode("utf-8") if body is not None else None
            with self._open(path, method=method, body=data, idem=idem) as response:
                return _json_response(response)
        except (OSError, HTTPException, ValueError):
            raise RequestIssue("StreamForge") from None

    def enqueue(self, url, idem, output="legacy", max_output_bytes=None):
        body = {"url": url}
        if output in ("mp4", "mp4_budget"):
            body["output"] = "mp4"
        elif output != "legacy":
            raise ValueError("Invalid persisted download output policy")
        if output == "mp4_budget":
            if type(max_output_bytes) is not int or not MIN_UPLOAD <= max_output_bytes <= MAX_UPLOAD:
                raise ValueError("Invalid persisted Telegram output budget")
            body["max_output_bytes"] = max_output_bytes
        elif max_output_bytes is not None:
            raise ValueError("Unexpected budget in an older download intent")
        return self._json("jobs", method="POST", body=body, idem=idem)

    def status(self, identifier):
        return self._json("jobs/" + job_id(identifier))

    def cancel(self, identifier):
        return self._json("jobs/" + job_id(identifier) + "/cancel", method="POST", body={})

    def fetch_media(self, identifier, target, size):
        deadline = time.monotonic() + 90
        try:
            with self._open(f"jobs/{job_id(identifier)}/files/media", method="GET") as response:
                lengths = response.headers.get_all("Content-Length", [])
                if (
                    response.status != 200 or lengths != [str(size)]
                    or response.headers.get("Transfer-Encoding") is not None
                    or response.headers.get("Content-Encoding") not in (None, "identity")
                ):
                    raise InvalidArtifact("File response did not match the advertised artifact.")
                remaining = size
                while remaining:
                    if time.monotonic() > deadline:
                        raise RequestIssue("StreamForge")
                    data = response.read1(min(CHUNK, remaining))
                    if not data:
                        raise RequestIssue("StreamForge")
                    target.write(data)
                    remaining -= len(data)
            target.flush()
            target.seek(0)
        except (OSError, HTTPException, ValueError):
            raise RequestIssue("StreamForge") from None


class TelegramHTTP:
    def __init__(self, token, *, origin="https://api.telegram.org", proxy=None):
        if not re.fullmatch(r"[0-9]{1,20}:[A-Za-z0-9_-]{10,128}", token):
            raise ValueError("Set a valid TELEGRAM_BOT_TOKEN")
        self.base = checked_origin(origin) + "/bot" + token + "/"
        proxies = {}
        if proxy:
            endpoint = urlsplit(checked_origin(proxy))
            if endpoint.scheme != "http" or endpoint.hostname not in ("127.0.0.1", "::1") or not endpoint.port:
                raise ValueError("TELEGRAM_HTTP_PROXY must be a loopback HTTP proxy with a port")
            proxies["https"] = proxy
        self.opener = build_opener(ProxyHandler(proxies), NoRedirect())

    @staticmethod
    def _rejected(payload, status=None, *, method=None):
        if payload.get("ok") is False and type(payload.get("error_code")) is int:
            code = payload["error_code"]
            if 400 <= code < 500 and status in (None, code):
                params = payload.get("parameters")
                delay = _retry_after(params.get("retry_after")) if isinstance(params, dict) else None
                description = payload.get("description")
                format_rejection = (
                    method == "sendVideo" and status == code == 400
                    and isinstance(description, str) and len(description) <= 200
                    and description.strip().lower().removeprefix("bad request:").strip().rstrip(".")
                    in _VIDEO_FORMAT_ERRORS
                )
                return RequestIssue("Telegram", code, delay, rejected=True, video_format_rejected=format_rejection)
        return RequestIssue("Telegram", status)

    def _request(self, method, data, headers, timeout):
        request = Request(self.base + method, data=data, headers=headers, method="POST")
        try:
            with self.opener.open(request, timeout=timeout) as response:
                payload = _json_response(response)
                if payload.get("ok") is True and "result" in payload:
                    return payload["result"]
                raise self._rejected(payload)
        except HTTPError as exc:
            with exc:
                try:
                    error = self._rejected(_json_response(exc), exc.code, method=method)
                except (OSError, HTTPException, ValueError):
                    error = RequestIssue("Telegram", exc.code)
                raise error from None
        except (OSError, HTTPException, ValueError):
            raise RequestIssue("Telegram") from None

    def json(self, method, payload, timeout=15):
        return self._request(method, json.dumps(payload).encode("utf-8"),
                             {"Content-Type": "application/json"}, timeout)

    def upload(self, chat, identifier, file, spec, job=None, *, document_fallback=False):
        size, content_type, ext, video = spec
        video = video and not document_fallback
        method, field = ("sendVideo", "video") if video else ("sendDocument", "document")
        boundary = uuid4().hex
        canonical_id = job_id(identifier)
        name = f"streamforge-{canonical_id}.{ext}"
        caption = f"Job {canonical_id}"
        summary = media_summary(job)
        if summary:
            caption += "\n" + summary
        if document_fallback:
            caption += "\n" + VIDEO_FALLBACK_CAPTION
        head = (
            f"--{boundary}\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n{chat}\r\n"
            f"--{boundary}\r\nContent-Disposition: form-data; name=\"caption\"\r\n\r\n{caption}\r\n"
            f"--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{name}\"\r\n"
            f"Content-Type: {content_type}\r\n\r\n"
        ).encode("ascii")
        tail = f"\r\n--{boundary}--\r\n".encode("ascii")

        def body():
            deadline = time.monotonic() + 180
            yield head
            remaining = size
            while remaining:
                if time.monotonic() > deadline:
                    raise TimeoutError("Upload deadline")
                chunk = file.read(min(CHUNK, remaining))
                if not chunk:
                    raise OSError("Temporary file ended early")
                yield chunk
                remaining -= len(chunk)
            yield tail

        result = self._request(method, body(), {
            "Content-Type": "multipart/form-data; boundary=" + boundary,
            "Content-Length": str(len(head) + size + len(tail)),
        }, 35)
        if (
            not isinstance(result, dict) or type(result.get("message_id")) is not int
            or result["message_id"] <= 0 or not isinstance(result.get("chat"), dict)
            or type(result["chat"].get("id")) is not int or result["chat"]["id"] != chat
        ):
            raise RequestIssue("Telegram")
        # A confirmed message from sendVideo can already contain a document.
        # Treat that as delivery; sending again could create a second message.
        for accepted_field in (("video", "document") if video else ("document",)):
            media = result.get(accepted_field)
            if isinstance(media, dict) and isinstance(media.get("file_id"), str) and media["file_id"]:
                return result["message_id"], accepted_field
        raise RequestIssue("Telegram")
