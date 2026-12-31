# Deployment paths

| Use case | Guide |
| --- | --- |
| Ubuntu host, primary path | [Ubuntu systemd](../deploy/ubuntu/README.md) |
| Container on a supported Docker host, native-only | [Docker Compose](#native-docker-compose) |
| Windows development and single-user testing | [Windows](windows.md) |
| External YouTube on Linux or Windows | [Independent egress policy](production-egress.md) |

Do not publish StreamForge itself as an anonymous public download endpoint. Put trusted app auth, user/tenant mapping, rate/size limits, and TLS at your ingress. Keep `/metrics` on a private monitoring path using a separate configured admin tenant key. `/readyz` is a local service/SQLite readiness probe, not proof of provider access or egress isolation.

## Native Docker Compose

The existing Dockerfile builds the Rust application and installs FFmpeg/ffprobe. It has **no Node.js or yt-dlp** and the Compose file does not enforce restricted provider egress. This is a separate native path, not the Ubuntu external systemd deployment. Its host port is loopback-only even though the app listens on the container interface; use a supported Docker release and verify actual host exposure. In a normal container, `127.0.0.1` means the container, not the Ubuntu host or another service.

Run only on an operator-controlled machine; these commands trigger a build and start a container when *you* run them:

~~~bash
export STREAMFORGE_API_KEY="$(python3 -c 'import secrets; print(secrets.token_urlsafe(32))')"
docker compose up --build -d
curl -fsS http://127.0.0.1:8080/readyz
~~~

The Compose example passes the key as a process environment variable; Docker/container administrators can inspect it. Keep Docker access private. Use an independently managed secret/credential pattern for production. The named volume preserves state across container replacements; do **not** delete or use `docker compose down -v` if you need to keep jobs. Configure `config/docker.toml` through an operator-managed override and narrowly allowlist direct media hosts as required. Check the actual base image and pinned dependencies in the destination before releasing a container; the example is not an immutable, signed production image.

## State, updates, rollback

Keep one writer/service per local data directory. External scratch, SQLite/WAL, and temporary assembly require real disk headroom; the built-in logical storage budget is not a filesystem quota. Keep state off a shared volume that does not support local SQLite and advisory file locks.

Stop admissions and drain active work before maintenance. Stop the service and wait for its process family to exit. Save a private consistent copy of the entire data directory, including SQLite/WAL and artifacts, plus a separate secured config backup. This preserves restart checkpoints and matching file references. Never copy just a live database file. Test restoration on a fresh instance and volume. The 0.1 → 0.2 SQLite migration is not reversible by editing a version flag; restore the pre-upgrade snapshot if rolling back across it.

Use `/readyz` after each restart and a synthetic local smoke that submits, verifies and fetches an artifact using an application tenant. Verify real Linux egress/cgroup behavior separately for an external deployment.
