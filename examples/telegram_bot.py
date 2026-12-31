#!/usr/bin/env python3
"""Private StreamForge Telegram bot. Starts networking only when run explicitly."""

import contextlib
import os
from pathlib import Path
import re
import sqlite3
import sys
import tempfile
import threading
import time
from urllib.parse import urlsplit
from uuid import uuid4

from telegram_transport import (
    InvalidArtifact, OversizeArtifact, MIN_UPLOAD, MAX_UPLOAD, RequestIssue, StreamForgeHTTP, TelegramHTTP,
    VIDEO_FALLBACK_CAPTION, job_id, media_artifact, media_summary, upload_spec,
)


MAX_COMMANDS = 24
MAX_PENDING = 4
POLL_SECONDS = 4
MAX_WAIT = 60 * 60
MAX_ENQUEUE_RECOVERY = 24 * 60 * 60
CANCEL_UNCONFIRMED = "Delivery stopped; StreamForge cancellation is not confirmed."
MAX_UPLOAD_ATTEMPTS = 3
HELP = (
    "Send /download URL to get a file you have permission to download. "
    "The bot requests MP4, prefers inline video and shows quality and size when available.\n"
    "/status JOB_UUID · /cancel JOB_UUID · /get JOB_UUID (retry a delivery) · /jobs\n"
    "/resume SUBMISSION_ID retries an unconfirmed submission with its original request key.\n"
    "/forget SUBMISSION_ID stops retrying an unconfirmed submission in the bot."
)


@contextlib.contextmanager
def lock_state(directory):
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    file = (directory / "bot.lock").open("a+b")
    try:
        try:
            if os.name == "nt":
                import msvcrt
                if file.tell() == 0:
                    file.write(b"\0")
                    file.flush()
                file.seek(0)
                msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl
                fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            raise BotError("The bot state directory is already in use.") from None
        yield
    finally:
        file.close()


class BotError(RuntimeError):
    pass


class Journal:
    """One serialized SQLite connection, no transaction held during networking."""

    def __init__(self, path, scope):
        self.lock = threading.Lock()
        self.db = sqlite3.connect(path, check_same_thread=False)
        self.db.row_factory = sqlite3.Row
        try:
            with self.db:
                self.db.executescript("""
                    PRAGMA secure_delete=ON;
                    PRAGMA synchronous=FULL;
                    CREATE TABLE IF NOT EXISTS bot (
                        scope TEXT NOT NULL, epoch TEXT NOT NULL, offset INTEGER NOT NULL,
                        touched REAL NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS commands (
                        update_id INTEGER PRIMARY KEY, kind TEXT NOT NULL,
                        arg TEXT NOT NULL, born REAL NOT NULL,
                        attempts INTEGER NOT NULL DEFAULT 0, due REAL NOT NULL DEFAULT 0,
                        paused INTEGER NOT NULL DEFAULT 0, deadline REAL NOT NULL DEFAULT 0,
                        output TEXT NOT NULL DEFAULT 'legacy', max_output_bytes INTEGER
                    );
                    CREATE TABLE IF NOT EXISTS jobs (
                        id TEXT PRIMARY KEY, state TEXT NOT NULL, note TEXT NOT NULL,
                        born REAL NOT NULL, due REAL NOT NULL, failures INTEGER NOT NULL,
                        uploads INTEGER NOT NULL, document_fallback INTEGER NOT NULL DEFAULT 0
                    );
                """)
                columns = {row["name"] for row in self.db.execute("PRAGMA table_info(commands)")}
                for name, kind in (("attempts", "INTEGER"), ("due", "REAL"),
                                   ("paused", "INTEGER"), ("deadline", "REAL")):
                    if name not in columns:
                        self.db.execute(f"ALTER TABLE commands ADD COLUMN {name} {kind} NOT NULL DEFAULT 0")
                row = self.db.execute("SELECT scope FROM bot").fetchone()
                if row is None:
                    self.db.execute("INSERT INTO bot VALUES (?, ?, 0, ?)",
                                    (scope, uuid4().hex, time.time()))
                elif row["scope"] != scope:
                    raise BotError("Use a separate state directory for this bot, user or server.")
                if "output" not in columns:
                    # Every pre-upgrade intent must replay its original URL-only body,
                    # even if it is paused, has already attempted POST, or is not sent yet.
                    self.db.execute("ALTER TABLE commands ADD COLUMN output TEXT NOT NULL DEFAULT 'legacy'")
                if "max_output_bytes" not in columns:
                    # Older MP4 intents sent output but no cap; NULL means not supplied,
                    # not a default to be substituted from today's configuration.
                    self.db.execute("ALTER TABLE commands ADD COLUMN max_output_bytes INTEGER")
                job_columns = {row["name"] for row in self.db.execute("PRAGMA table_info(jobs)")}
                if "document_fallback" not in job_columns:
                    self.db.execute("ALTER TABLE jobs ADD COLUMN document_fallback INTEGER NOT NULL DEFAULT 0")
                self.db.execute(
                    "UPDATE jobs SET state='uncertain', note=? WHERE state='sending'",
                    ("Delivery may have succeeded before restart. Check the chat before using /get.",),
                )
        except BaseException:
            self.db.close()
            raise

    def close(self):
        self.db.close()

    def offset(self):
        with self.lock:
            row = self.db.execute("SELECT offset, touched FROM bot").fetchone()
            # Telegram may choose a new random update ID after one week of silence.
            return row["offset"] if row["touched"] > time.time() - 6 * 86400 else 0

    def accept(self, number, command, upload_limit=MAX_UPLOAD):
        """Store a command and advance the offset in the same commit."""
        now = time.time()
        with self.lock, self.db:
            self.db.execute("DELETE FROM commands WHERE paused=1 AND born<=?",
                            (now - MAX_ENQUEUE_RECOVERY,))
            row = self.db.execute("SELECT offset, touched FROM bot").fetchone()
            if row["touched"] > now - 6 * 86400 and number < row["offset"]:
                return True
            if row["touched"] <= now - 6 * 86400:
                # Old updates cannot be replayed by Telegram after its 24-hour retention.
                # Preserve any existing commands, but do not reuse an old idempotency key.
                if self.db.execute("SELECT 1 FROM commands LIMIT 1").fetchone():
                    return False
                self.db.execute("UPDATE bot SET epoch=?", (uuid4().hex,))
            if command is not None:
                count = self.db.execute("SELECT count(*) FROM commands").fetchone()[0]
                if count >= MAX_COMMANDS:
                    return False
                is_download = command[0] == "/download"
                output = "mp4_budget" if is_download else "legacy"
                if is_download and (type(upload_limit) is not int or not MIN_UPLOAD <= upload_limit <= MAX_UPLOAD):
                    raise ValueError("Invalid configured Telegram upload limit")
                budget = upload_limit if is_download else None
                self.db.execute(
                    "INSERT OR IGNORE INTO commands(update_id,kind,arg,born,output,max_output_bytes) "
                    "VALUES (?, ?, ?, ?, ?, ?)",
                    (number, *command, now, output, budget),
                )
            self.db.execute("UPDATE bot SET offset=?, touched=?", (number + 1, now))
        return True

    def command(self):
        with self.lock:
            return self.db.execute(
                "SELECT * FROM commands WHERE paused=0 AND due<=? ORDER BY rowid LIMIT 1",
                (time.time(),),
            ).fetchone()

    def submissions(self):
        with self.lock:
            return list(self.db.execute(
                "SELECT update_id, paused FROM commands WHERE kind='/download' AND attempts>0 ORDER BY rowid"
            ))

    def awaiting_url(self, url, current):
        with self.lock:
            return self.db.execute(
                "SELECT update_id FROM commands WHERE kind='/download' AND attempts>0 AND arg=? AND update_id<>?",
                (url, current),
            ).fetchone()

    def begin_enqueue(self, number):
        with self.lock, self.db:
            self.db.execute("UPDATE commands SET attempts=attempts+1 WHERE update_id=?", (number,))

    def defer_enqueue(self, number, delay=0, *, paused=False):
        with self.lock, self.db:
            self.db.execute("UPDATE commands SET due=?, paused=? WHERE update_id=?",
                            (time.time() + delay, int(paused), number))

    def resume_enqueue(self, identifier, number):
        now = time.time()
        with self.lock, self.db:
            cursor = self.db.execute("""
                UPDATE commands SET paused=0, due=?, deadline=min(?, born+?)
                WHERE update_id=? AND kind='/download' AND paused=1 AND born>?
            """, (now, now + MAX_WAIT, MAX_ENQUEUE_RECOVERY, identifier,
                  now - MAX_ENQUEUE_RECOVERY))
            if cursor.rowcount == 1:
                self.db.execute("DELETE FROM commands WHERE update_id=?", (number,))
                return True
            return False

    def forget_enqueue(self, identifier, number):
        with self.lock, self.db:
            cursor = self.db.execute(
                "DELETE FROM commands WHERE update_id=? AND kind='/download' AND attempts>0",
                (identifier,),
            )
            if cursor.rowcount == 1:
                self.db.execute("DELETE FROM commands WHERE update_id=?", (number,))
                return True
            return False

    def finish_command(self, number, identifier=None):
        with self.lock, self.db:
            if identifier is not None:
                now = time.time()
                self.db.execute(
                    "INSERT OR IGNORE INTO jobs(id,state,note,born,due,failures,uploads) "
                    "VALUES (?, 'pending', '', ?, ?, 0, 0)",
                    (identifier, now, now),
                )
            self.db.execute("DELETE FROM commands WHERE update_id=?", (number,))
            self.db.execute("""
                DELETE FROM jobs WHERE state NOT IN ('pending', 'sending') AND id NOT IN (
                    SELECT id FROM jobs WHERE state NOT IN ('pending', 'sending')
                    ORDER BY born DESC LIMIT 256
                )
            """)

    def idempotency(self, number):
        with self.lock:
            return f"sf-telegram-{self.db.execute('SELECT epoch FROM bot').fetchone()[0]}-{number}"

    def count_active(self):
        with self.lock:
            return self.db.execute(
                """SELECT (
                    SELECT count(*) FROM jobs WHERE state IN ('pending', 'sending')
                ) + (
                    SELECT count(*) FROM commands WHERE kind='/download' AND attempts>0
                )"""
            ).fetchone()[0]

    def get(self, identifier):
        with self.lock:
            return self.db.execute("SELECT * FROM jobs WHERE id=?", (identifier,)).fetchone()

    def recent(self):
        with self.lock:
            return list(self.db.execute("SELECT id, state FROM jobs ORDER BY born DESC LIMIT 10"))

    def due(self):
        with self.lock:
            return self.db.execute(
                "SELECT * FROM jobs WHERE state='pending' AND due<=? ORDER BY due LIMIT 1",
                (time.time(),),
            ).fetchone()

    def transition(self, identifier, previous, state, note="", *, delay=0, failures=0, upload=False):
        with self.lock, self.db:
            cursor = self.db.execute("""
                UPDATE jobs SET state=?, note=?, due=?, failures=?, uploads=uploads+?
                WHERE id=? AND state=?
            """, (state, note, time.time() + delay, failures, int(upload), identifier, previous))
            return cursor.rowcount == 1

    def queue_document_fallback(self, identifier):
        # The first upload definitively failed. Persist the new method before
        # scheduling it, so even after restart the video request isn't replayed.
        with self.lock, self.db:
            self.db.execute("""
                UPDATE jobs SET state='pending', note=?, due=?, failures=0, uploads=0, document_fallback=1
                WHERE id=? AND state='sending' AND document_fallback=0
            """, ("Telegram rejected the video format. File delivery queued.", time.time(), identifier))

    def retry_delivery(self, identifier, number):
        with self.lock, self.db:
            cursor = self.db.execute("""
                UPDATE jobs SET state='pending', note='', born=?, due=?, failures=0, uploads=0
                WHERE id=? AND state IN ('uncertain', 'rejected', 'oversize', 'paused')
                AND ((SELECT count(*) FROM jobs WHERE state IN ('pending','sending'))
                     + (SELECT count(*) FROM commands WHERE kind='/download' AND attempts>0)) < ?
            """, (time.time(), time.time(), identifier, MAX_PENDING))
            if cursor.rowcount == 1:
                # The command and its effect are atomic; a crash can't replay this /get.
                self.db.execute("DELETE FROM commands WHERE update_id=?", (number,))
                return True
            return False


def command_for(update, allowed_user):
    message = update.get("message")
    if not isinstance(message, dict):
        return None
    sender, chat = message.get("from"), message.get("chat")
    if (
        not isinstance(sender, dict) or type(sender.get("id")) is not int
        or sender["id"] != allowed_user or sender.get("is_bot") is True
        or not isinstance(chat, dict) or type(chat.get("id")) is not int
        or chat["id"] != allowed_user or chat.get("type") != "private"
    ):
        return None
    text = message.get("text")
    if not isinstance(text, str) or not text.lstrip().startswith("/"):
        return None
    parts = text.split(maxsplit=1)
    if parts[0] not in {"/start", "/download", "/status", "/cancel", "/get", "/jobs", "/resume", "/forget"}:
        return ("/start", "")
    arg = parts[1].strip() if len(parts) == 2 else ""
    if len(arg) > 4096:
        return ("/invalid", "")
    return (parts[0], arg)


def checked_url(value):
    parsed = urlsplit(value)
    if (
        not value or len(value) > 4096 or any(char.isspace() or ord(char) < 32 for char in value)
        or parsed.scheme not in {"http", "https"} or not parsed.hostname
        or parsed.username is not None or parsed.password is not None
    ):
        raise ValueError("Invalid media URL")
    return value


def error_text(issue):
    if issue.status in {401, 403}:
        return "StreamForge rejected authorization. Check the local API key."
    if issue.status in {404, 410}:
        return "The job or file is unavailable or expired."
    if issue.status == 429:
        return "StreamForge is busy or rate limited. Try again later."
    if issue.transient:
        return "StreamForge did not confirm the request. Check the server and try again later."
    return f"StreamForge rejected the request (HTTP {issue.status})."


class Bot:
    def __init__(self, streamforge, telegram, journal, directory, allowed_user, limit=MAX_UPLOAD):
        self.sf = streamforge
        self.tg = telegram
        self.db = journal
        self.directory = directory
        self.user = allowed_user
        self.limit = limit
        self.stop = threading.Event()
        self.thread_failed = threading.Event()

    def reply(self, answer):
        args = {"chat_id": self.user, "text": answer}
        try:
            self.tg.json("sendMessage", args)
        except RequestIssue as exc:
            # Unknown send outcomes aren't retried. A Telegram-confirmed 429 is safe.
            if (exc.status == 429 and exc.rejected and exc.retry_after is not None
                    and exc.retry_after <= 10 and not self.stop.wait(max(1, exc.retry_after))):
                with contextlib.suppress(RequestIssue):
                    self.tg.json("sendMessage", args)

    def accept_updates(self, updates):
        if not isinstance(updates, list):
            raise RequestIssue("Telegram")
        if any(not isinstance(item, dict) or type(item.get("update_id")) is not int
               or not 0 <= item["update_id"] < 2**63 - 1 for item in updates):
            raise RequestIssue("Telegram")
        for item in sorted(updates, key=lambda val: val["update_id"]):
            if not self.db.accept(item["update_id"], command_for(item, self.user), self.limit):
                return False
        return True

    def execute_command(self):
        row = self.db.command()
        if row is None:
            return False
        kind, arg, number = row["kind"], row["arg"], row["update_id"]
        if kind == "/download":
            return self._download(row)
        try:
            if time.time() - row["born"] > MAX_WAIT:
                answer = "This command expired while the bot was offline. Send it again if needed."
            elif kind == "/jobs":
                lines = [f"{job['id']}: {job['state']}" for job in self.db.recent()]
                lines.extend(
                    f"Submission {submission['update_id']}: "
                    + ("paused, use /resume" if submission["paused"] else "awaiting StreamForge confirmation")
                    for submission in self.db.submissions()
                )
                answer = "\n".join(lines) or "No recorded jobs."
            elif kind in {"/resume", "/forget"}:
                if not re.fullmatch(r"[0-9]{1,19}", arg) or int(arg) >= 2**63 - 1:
                    answer = f"Use {kind} SUBMISSION_ID with the numeric ID shown in /jobs."
                elif kind == "/forget":
                    if self.db.forget_enqueue(int(arg), number):
                        answer = f"The bot stopped retrying submission {arg}. This does not cancel any server job."
                    else:
                        answer = "There is no matching unconfirmed submission. Use /jobs."
                elif self.db.resume_enqueue(int(arg), number):
                    answer = f"Submission {arg} will retry using its original request key."
                else:
                    answer = "This submission is not paused or its recovery window has expired. Use /jobs."
            elif kind in {"/status", "/cancel", "/get"}:
                answer = self._job_command(kind, job_id(arg), number)
            else:
                answer = HELP
        except ValueError:
            answer = "Invalid job ID. " + HELP
        self.db.finish_command(number)
        self.reply(answer)
        return True

    def _download(self, row):
        number, attempts = row["update_id"], row["attempts"]
        deadline = row["deadline"] or row["born"] + MAX_WAIT
        identifier = None
        try:
            if time.time() > deadline:
                if attempts:
                    self._pause_enqueue(number)
                    return True
                answer = "This command expired while the bot was offline. Send it again if needed."
            else:
                url = checked_url(row["arg"])
                duplicate = self.db.awaiting_url(url, number) if not attempts else None
                if duplicate:
                    answer = f"Submission {duplicate['update_id']} already awaits confirmation. Use /jobs."
                elif not attempts and self.db.count_active() >= MAX_PENDING:
                    answer = "The bot is busy. Wait for a job to finish or use /jobs."
                else:
                    self.db.begin_enqueue(number)
                    try:
                        result = self.sf.enqueue(url, self.db.idempotency(number),
                                                 row["output"], row["max_output_bytes"])
                        identifier = job_id(result.get("id"))
                    except (RequestIssue, ValueError) as exc:
                        issue = exc if isinstance(exc, RequestIssue) else RequestIssue("StreamForge")
                        if issue.transient:
                            delay = max(2, issue.retry_after or 2**min(attempts + 1, 6))
                            if time.time() + delay <= deadline:
                                self.db.defer_enqueue(number, delay)
                                if not attempts:
                                    self.reply(f"Submission {number} is unconfirmed. "
                                               "The bot will retry with the same request key. Use /jobs.")
                            else:
                                self._pause_enqueue(number)
                            return True
                        if attempts or not 400 <= issue.status < 500:
                            self._pause_enqueue(number)
                            return True
                        raise issue
                    answer = f"Queued: {identifier}\nI will send the file here when ready."
                    if row["output"] == "mp4_budget":
                        answer += (f"\nRequested output: MP4, up to {row['max_output_bytes']:,} bytes. "
                                   "Quality depends on the available sources and size budget.")
                    elif row["output"] == "mp4":
                        answer += "\nRequested output: MP4; quality depends on the selected source."
        except RequestIssue as exc:
            answer = error_text(exc)
        except ValueError:
            answer = "Invalid media URL. " + HELP
        self.db.finish_command(number, identifier)
        self.reply(answer)
        return True

    def _pause_enqueue(self, number):
        self.db.defer_enqueue(number, paused=True)
        self.reply(f"Submission {number} is unconfirmed. Check StreamForge; "
                   f"use /resume {number} to retry the same request, not /download again.")

    def _job_command(self, command, identifier, number):
        row = self.db.get(identifier)
        if row is None:
            return "This bot has no record of that job. Use /jobs."
        if command == "/status":
            try:
                job = self.sf.status(identifier)
                status = job.get("state")
                if status not in {"queued", "running", "completed", "failed", "cancelled", "expired"}:
                    status = "unknown"
                answer = f"{identifier}: StreamForge {status}; delivery {row['state']}."
                details = media_summary(job)
                if details and details not in row["note"]:
                    answer += "\n" + details
            except (RequestIssue, TypeError):
                answer = f"{identifier}: StreamForge unavailable; delivery {row['state']}."
            return f"{answer}\n{row['note']}".rstrip()
        if command == "/get":
            if self.db.retry_delivery(identifier, number):
                return f"Delivery queued again: {identifier}."
            return f"This delivery cannot be retried now ({row['state']}). Use /status for details."
        if row["state"] == "sending":
            return "An upload is already in progress. It cannot safely be recalled."
        if row["state"] != "cancelled" or row["note"] != CANCEL_UNCONFIRMED:
            if not self.db.transition(identifier, "pending", "cancelled", CANCEL_UNCONFIRMED):
                latest = self.db.get(identifier)
                if latest["state"] == "sending":
                    return "An upload is already in progress. It cannot safely be recalled."
                return f"No pending delivery to cancel ({latest['state']})."
        # Replaying /cancel after a restart is safe; a terminal job returns 409.
        try:
            self.sf.cancel(identifier)
            note = f"Cancellation requested: {identifier}."
        except RequestIssue as exc:
            if exc.status != 409:
                return CANCEL_UNCONFIRMED
            note = f"StreamForge is already finished; automatic delivery stopped: {identifier}."
        self.db.transition(identifier, "cancelled", "cancelled", note)
        return note

    def _finish_pending(self, row, state, note):
        if self.db.transition(row["id"], "pending", state, note):
            self.reply(f"{row['id']}: {note}")

    def _retry_read(self, row, issue):
        failures = row["failures"] + 1
        delay = max(POLL_SECONDS, issue.retry_after or 2**failures)
        if issue.transient and failures <= 4 and delay <= 300:
            self.db.transition(row["id"], "pending", "pending", delay=delay, failures=failures)
        else:
            note = error_text(issue)
            self._finish_pending(row, "paused", note + " Use /get to try delivery again.")

    def deliver_one(self):
        row = self.db.due()
        if row is None:
            return False
        identifier = row["id"]
        if time.time() > row["born"] + MAX_WAIT:
            self._finish_pending(row, "paused", "Delivery timed out waiting for StreamForge. Use /get to retry.")
            return True
        job = None
        try:
            job = self.sf.status(identifier)
            if job_id(job.get("id")) != identifier:
                raise ValueError("Unexpected job ID")
            state = job.get("state")
            if state in ("queued", "running"):
                self.db.transition(identifier, "pending", "pending", delay=POLL_SECONDS)
                return True
            if state in ("failed", "cancelled", "expired"):
                self._finish_pending(row, state, f"StreamForge job {state}.")
                return True
            if state != "completed":
                raise ValueError("Unexpected job state")
            artifact = media_artifact(job)
            if artifact is None:
                raise InvalidArtifact("StreamForge did not publish a media file for this job.")
            spec = upload_spec(artifact, self.limit)
            with tempfile.TemporaryFile(dir=self.directory) as file:
                self.sf.fetch_media(identifier, file, spec[0])
                # Mark the attempt durably before any bytes can reach Telegram.
                if self.stop.is_set() or not self.db.transition(identifier, "pending", "sending", upload=True):
                    return True
                self._send_file(row, file, spec, job)
        except RequestIssue as exc:
            self._retry_read(row, exc)
        except InvalidArtifact as exc:
            state = "oversize" if isinstance(exc, OversizeArtifact) else "rejected"
            summary = media_summary(job)
            self._finish_pending(row, state, str(exc) + ("\n" + summary if summary else ""))
        except ValueError:
            self._retry_read(row, RequestIssue("StreamForge"))
        except OSError:
            self._finish_pending(row, "paused", "Could not create or use the private temporary file.")
        return True

    def _send_file(self, row, file, spec, job):
        identifier = row["id"]
        document_fallback = bool(row["document_fallback"])
        try:
            message_id, field = self.tg.upload(self.user, identifier, file, spec, job,
                                               document_fallback=document_fallback)
        except RequestIssue as exc:
            if spec[3] and not document_fallback and exc.video_format_rejected:
                self.db.queue_document_fallback(identifier)
                return
            if (exc.status == 429 and exc.rejected and exc.retry_after is not None
                    and exc.retry_after <= 300 and row["uploads"] + 1 < MAX_UPLOAD_ATTEMPTS):
                self.db.transition(identifier, "sending", "pending", "Telegram rate limited the upload.",
                                   delay=max(1, exc.retry_after))
                return
            if exc.rejected:
                state, note = "rejected", f"Telegram rejected the upload (HTTP {exc.status}). Use /get to retry."
            else:
                state, note = "uncertain", "Telegram did not confirm delivery. Check the chat before using /get."
            if self.db.transition(identifier, "sending", state, note):
                self.reply(f"{identifier}: {note}")
        else:
            summary = media_summary(job)
            note = f"Telegram message #{message_id}." + ("\n" + summary if summary else "")
            if document_fallback:
                note += "\n" + VIDEO_FALLBACK_CAPTION
            elif spec[3] and field == "document":
                note += "\nTelegram returned the video upload as a file."
            self.db.transition(identifier, "sending", "delivered", note)

    def _worker(self, step):
        try:
            while not self.stop.is_set():
                if not step():
                    self.stop.wait(0.3)
        except Exception:
            # Do not let a traceback expose URLs, paths or credentials.
            self.thread_failed.set()
            self.stop.set()

    def run(self):
        workers = [threading.Thread(target=self._worker, args=(step,))
                   for step in (self.execute_command, self.deliver_one)]
        for worker in workers:
            worker.start()
        try:
            while not self.stop.is_set():
                try:
                    updates = self.tg.json("getUpdates", {
                        "offset": self.db.offset(), "limit": MAX_COMMANDS,
                        "timeout": 25, "allowed_updates": ["message"],
                    }, timeout=38)
                    if not self.accept_updates(updates):
                        self.stop.wait(0.5)
                except RequestIssue as exc:
                    if exc.status == 409:
                        raise BotError("Telegram polling conflict. Stop the other bot or clear its webhook yourself.") from None
                    if not exc.transient:
                        raise BotError(f"Telegram rejected polling (HTTP {exc.status}). Check the token or proxy.") from None
                    if exc.retry_after and exc.retry_after > 300:
                        raise BotError("Telegram requested a long pause. Wait before restarting the bot.") from None
                    self.stop.wait(max(3, exc.retry_after or 0))
        finally:
            self.stop.set()
            for worker in workers:
                worker.join()
        if self.thread_failed.is_set():
            raise BotError("A bot worker stopped unexpectedly. The delivery journal was kept.")


def configure():
    required = ("TELEGRAM_BOT_TOKEN", "TELEGRAM_ALLOWED_USER_ID", "STREAMFORGE_API_KEY")
    if any(not os.environ.get(name) for name in required):
        raise BotError("Set TELEGRAM_BOT_TOKEN, TELEGRAM_ALLOWED_USER_ID and STREAMFORGE_API_KEY locally.")
    token = os.environ["TELEGRAM_BOT_TOKEN"]
    user_text = os.environ["TELEGRAM_ALLOWED_USER_ID"]
    limit_text = os.environ.get("TELEGRAM_UPLOAD_LIMIT_BYTES", str(MAX_UPLOAD))
    if not re.fullmatch(r"[1-9][0-9]{0,15}", user_text) or not re.fullmatch(r"[1-9][0-9]{0,7}", limit_text):
        raise BotError("Set a positive numeric Telegram user ID and upload limit.")
    user, limit = int(user_text), int(limit_text)
    if not MIN_UPLOAD <= limit <= MAX_UPLOAD:
        raise BotError(f"TELEGRAM_UPLOAD_LIMIT_BYTES must be between {MIN_UPLOAD} and {MAX_UPLOAD}.")
    tg = TelegramHTTP(token, proxy=os.environ.get("TELEGRAM_HTTP_PROXY"))
    sf = StreamForgeHTTP(os.environ.get("STREAMFORGE_SERVER", "http://127.0.0.1:8080"),
                         os.environ["STREAMFORGE_API_KEY"])
    bot_number = token.split(":", 1)[0]
    local_app = os.environ.get("LOCALAPPDATA") if os.name == "nt" else None
    private_root = Path(local_app) if local_app else Path.home() / ".local" / "state"
    override = os.environ.get("TELEGRAM_STATE_DIR")
    directory = Path(override) if override else private_root / "StreamForge" / "telegram" / bot_number
    return sf, tg, directory, user, limit, f"{bot_number}/{user}/{sf.base}"


def main():
    if os.name != "nt":
        os.umask(0o077)
    try:
        sf, tg, directory, user, limit, scope = configure()
        with lock_state(directory):
            db = Journal(directory / "bot.sqlite3", scope)
            try:
                print("Private StreamForge bot started. Press Ctrl+C to stop.", flush=True)
                Bot(sf, tg, db, directory, user, limit).run()
            finally:
                db.close()
    except KeyboardInterrupt:
        return 0
    except BotError as exc:
        print(str(exc), file=sys.stderr)
        return 1
    except (OSError, sqlite3.Error, ValueError):
        print("Bot configuration or local state is invalid. Check the environment and state directory.",
              file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
