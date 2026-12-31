#!/usr/bin/python3
"""Ubuntu systemd entry point. Preflight checks local dependencies; it never installs them."""

import hashlib
import os
from pathlib import Path
import re
import socket
import stat
import subprocess
import sys
import tempfile
import tomllib
import zipfile


APP = Path("/opt/streamforge/bin/streamforge")
CONFIG = Path("/etc/streamforge/config.toml")
STATE = Path("/var/lib/streamforge")
TOOL_LIMIT = 256 * 1024 * 1024


class PreflightError(Exception):
    pass


def trusted_file(path, label, *, executable=False):
    """Use only the administrator-controlled, non-symlink layout in this template."""
    if not isinstance(path, str) or not path:
        raise PreflightError(f"{label} needs an absolute file path")
    path = Path(path)
    if not path.is_absolute() or ".." in path.parts:
        raise PreflightError(f"{label} needs an absolute file path")
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise PreflightError(f"{label} must be a root-owned regular file, not group/world writable")
    for parent in path.parents:
        info = parent.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise PreflightError(f"{label} must be under root-owned, non-symlink directories")
    if executable and not os.access(path, os.X_OK):
        raise PreflightError(f"{label} is not executable by the service account")
    return path


def local_port(value, pattern, label):
    match = re.fullmatch(pattern, value) if isinstance(value, str) else None
    if not match or not 1 <= int(match.group(1)) <= 65535:
        raise PreflightError(f"{label} must use a literal 127.0.0.1 address with a valid port")
    return int(match.group(1))


def checked_config():
    path = trusted_file(str(CONFIG), "configuration")
    with path.open("rb") as source:
        raw = source.read(256 * 1024 + 1)
    if len(raw) > 256 * 1024:
        raise PreflightError("configuration exceeds the template limit")
    config = tomllib.loads(raw.decode("utf-8"))
    api_port = local_port(config.get("bind"), r"127\.0\.0\.1:([1-9][0-9]{0,4})", "API bind")
    if config.get("data_dir") != str(STATE):
        raise PreflightError("configuration data_dir must match the systemd StateDirectory")
    state_info = STATE.lstat()
    if (not stat.S_ISDIR(state_info.st_mode) or state_info.st_uid != os.geteuid()
            or stat.S_IMODE(state_info.st_mode) != 0o700):
        raise PreflightError("systemd state directory must be owned by this service and mode 0700")
    return config, api_port


def service_env():
    # Build from an allowlist; ambient proxy and STREAMFORGE_* overrides do not carry over.
    return {"PATH": "/usr/bin:/bin", "HOME": str(STATE), "LANG": "C.UTF-8", "RUST_LOG": "info"}


def pinned_digest(path):
    digest = hashlib.sha256()
    read = 0
    with path.open("rb") as stream:
        while chunk := stream.read(1024 * 1024):
            read += len(chunk)
            if read > TOOL_LIMIT:
                raise PreflightError("yt-dlp exceeds the supported executable size")
            digest.update(chunk)
    if read == 0:
        raise PreflightError("yt-dlp is empty")
    return digest.hexdigest()


def version_output(args, environment, cwd):
    result = subprocess.run(
        args, check=True, timeout=15, cwd=cwd, env=environment,
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    )
    return result.stdout.strip()


def preflight(environment):
    config, api_port = checked_config()
    media = config.get("media", {})
    ffmpeg = trusted_file(media.get("ffmpeg"), "FFmpeg", executable=True)
    ffprobe = trusted_file(media.get("ffprobe"), "ffprobe", executable=True)
    if ffmpeg.name != "ffmpeg" or ffprobe.name != "ffprobe" or ffmpeg.parent != ffprobe.parent:
        raise PreflightError("install same-directory executables named ffmpeg and ffprobe")

    youtube = config.get("youtube", {})
    backend = youtube.get("backend", "native")
    if backend == "external":
        network = config.get("network", {})
        if network.get("egress") != "proxy" or youtube.get("trusted_egress") is not True:
            raise PreflightError("external mode requires an independently verified egress policy; see production-egress.md")
        proxy_port = local_port(network.get("http_proxy"), r"http://127\.0\.0\.1:([1-9][0-9]{0,4})/?", "proxy")
        if proxy_port == api_port:
            raise PreflightError("proxy and API ports must differ")
        extractor = trusted_file(youtube.get("executable"), "yt-dlp", executable=True)
        node = trusted_file(youtube.get("node"), "Node.js", executable=True)
        expected = youtube.get("sha256")
        if not isinstance(expected, str) or not re.fullmatch(r"[a-fA-F0-9]{64}", expected):
            raise PreflightError("external config needs a pinned yt-dlp SHA-256")
        if pinned_digest(extractor) != expected.lower():
            raise PreflightError("yt-dlp SHA-256 mismatch; the executable was not run")
        if not zipfile.is_zipfile(extractor):
            raise PreflightError("this Ubuntu template expects the Unix zipimport yt-dlp asset")

        with tempfile.TemporaryDirectory(prefix="streamforge-preflight-") as scratch:
            clean = {
                "PATH": os.pathsep.join((str(node.parent), str(ffmpeg.parent), "/usr/bin", "/bin")),
                "HOME": scratch, "TMPDIR": scratch, "TMP": scratch, "TEMP": scratch,
                "XDG_CONFIG_HOME": scratch, "XDG_CACHE_HOME": scratch, "LANG": "C.UTF-8",
                "PYTHONUTF8": "1", "PYTHONIOENCODING": "utf-8",
            }
            version = version_output([str(node), "--version"], clean, scratch)
            match = re.fullmatch(rb"v([0-9]+)\.[0-9]+\.[0-9]+", version)
            if not match or int(match.group(1)) < 22:
                raise PreflightError("use a supported Node.js release, at least Node 22")
            version = version_output([
                str(extractor), "--ignore-config", "--no-plugin-dirs", "--no-remote-components",
                "--no-cache-dir", "--version",
            ], clean, scratch)
            if not re.fullmatch(rb"[0-9]{4}\.[0-9]{2}\.[0-9]{2}(?:\.[0-9]+)?", version):
                raise PreflightError("pinned yt-dlp did not report a release version")
        with socket.create_connection(("127.0.0.1", proxy_port), timeout=2):
            pass
        print("Pinned yt-dlp and Node.js checked; loopback proxy listener reachable (not an egress-policy test).", flush=True)
    elif backend != "native":
        raise PreflightError("unknown YouTube backend")

    subprocess.run(
        [str(APP), "--config", str(CONFIG), "doctor"], check=True, timeout=30,
        env=environment, stdin=subprocess.DEVNULL,
    )


def api_key():
    directory = os.environ.get("CREDENTIALS_DIRECTORY")
    if not directory or not Path(directory).is_absolute():
        raise PreflightError("missing systemd credential directory")
    with (Path(directory) / "api-key").open("rb") as key_file:
        value = key_file.read(258).removesuffix(b"\n")
    if not 16 <= len(value) <= 256 or any(byte < 33 or byte > 126 for byte in value):
        raise PreflightError("invalid API key credential: expected one line of 16–256 visible ASCII characters")
    return value.decode("ascii")


def main():
    if len(sys.argv) != 2 or sys.argv[1] not in {"preflight", "serve"}:
        raise PreflightError("usage: service.py preflight|serve")
    if sys.platform != "linux" or sys.version_info < (3, 11) or os.geteuid() == 0:
        raise PreflightError("run on Linux with Python 3.11+ as the unprivileged service account")
    trusted_file(str(APP), "StreamForge", executable=True)
    environment = service_env()
    if sys.argv[1] == "preflight":
        preflight(environment)
        return
    checked_config()
    environment["STREAMFORGE_API_KEY"] = api_key()
    os.execve(APP, [str(APP), "--config", str(CONFIG), "serve"], environment)


if __name__ == "__main__":
    try:
        main()
    except PreflightError as error:
        print(f"StreamForge unit: {error}", file=sys.stderr)
        sys.exit(1)
    except (OSError, ValueError, subprocess.SubprocessError):
        print("StreamForge unit: local file, TOML, tool, or loopback preflight check failed", file=sys.stderr)
        sys.exit(1)
