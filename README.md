<p align="center">
  <img src="docs/assets/streamforge-banner.jpg" alt="StreamForge — Media Download Engine" width="100%" />
</p>

<p align="center">
  <img src="docs/assets/badge-rust.svg" alt="Rust engine" />
  <img src="docs/assets/badge-linux.svg" alt="Ubuntu primary target" />
  <img src="docs/assets/badge-windows.svg" alt="Windows x64" />
  <img src="docs/assets/badge-api.svg" alt="REST and SSE API" />
  <img src="docs/assets/badge-media.svg" alt="HTTP, HLS and DASH" />
  <img src="docs/assets/badge-quality.svg" alt="Automatic quality and per-job byte cap" />
  <img src="docs/assets/badge-license.svg" alt="Apache 2.0 license" />
</p>

# StreamForge

**A Linux-first Rust service for queueing and delivering authorized media.**

Submit a URL from your app, follow a durable job, then fetch the finished file. Ubuntu is the primary deployment target; Windows remains a supported development and private-testing path. Keep StreamForge behind your application rather than exposing it as a public downloader.

[Ubuntu deployment](deploy/ubuntu/README.md) · [API integration](docs/integration.md) · [Windows setup](docs/windows.md) · [Verification](docs/verification.md)

| Capability | What StreamForge provides |
| --- | --- |
| Durable jobs | SQLite queue, tenant keys, idempotency, cancellation, bounded retries and retention |
| Delivery | Authenticated REST and SSE, streamed artifact fetches, byte ranges |
| Media | Allowlisted direct HTTP(S), HLS/DASH, FFmpeg/ffprobe remux or explicit transcode |
| YouTube | Native extractor for compatible sources; optional pinned external adapter on Linux and Windows |
| Quality | Automatic compatible format selection and optional per-job byte cap with a reported downgrade reason |
| Clients | CLI, [Python](examples/python_client.py), [Next.js](examples/nextjs/README.md), [private Telegram bot](examples/telegram_bot.md) |

## Architecture

![StreamForge architecture — client, API, durable queue, media workers and private artifact storage](docs/assets/architecture.svg)

## Quick start on Ubuntu

Target: Ubuntu 24.04 LTS x86_64. The Ubuntu 26.04 LTS x86_64 and Windows x64 checks have explicit runner entries in the manual workflow. The latest source export has not yet been built and tested on Ubuntu; see the [verification record](docs/verification.md).

Install a current stable Rust toolchain from [rustup](https://rustup.rs/) and the Ubuntu build and media packages. These are instructions for an operator, not an installer or automatic build:

~~~bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends build-essential pkg-config libssl-dev ca-certificates ffmpeg python3 curl jq
cargo +stable build --workspace --release --locked
./target/release/streamforge --config config/streamforge.example.toml doctor
~~~

Start a native loopback instance with a fresh process-only test key. Keep this shell open:

~~~bash
export STREAMFORGE_API_KEY="$(python3 -c 'import secrets; print(secrets.token_urlsafe(32))')"
./target/release/streamforge --config config/streamforge.example.toml serve
~~~

From another terminal, confirm readiness with `curl -fsS http://127.0.0.1:8080/readyz`. To submit and fetch an authorized source, use the same test key and the [integration walkthrough](docs/integration.md). Direct sources require an explicit host allowlist. Do not enable external YouTube merely to get a green health check: the [Ubuntu systemd guide](deploy/ubuntu/README.md) separates the safe native baseline from the opt-in restricted egress profile.

## Deploy and integrate

| Path | Use it for |
| --- | --- |
| [Ubuntu + systemd](deploy/ubuntu/README.md) | Primary host deployment; non-root service, private SQLite and separate credentials |
| [Native Docker/Compose](docs/deploy.md#native-docker-compose) | Local or controlled native check; the image does **not** contain the external tools |
| [Windows](docs/windows.md) | Existing executable, portable FFmpeg, optional operator-supplied loopback proxy |
| [API integration](docs/integration.md) | Submit → status/SSE → fetch from a backend or Next.js server route |

The server's artifact and storage ceilings apply to every tenant. A client can request a smaller ceiling with `max_output_bytes`. Telegram uses its own upload budget; API and Next.js calls without that field do not inherit it. MP4 export is not a guarantee of playability in every client's inline video player.

## Security and verification

- API and artifacts require tenant credentials; keys belong on your trusted backend, never in the browser or a URL.
- The external extractor **does not** use the native client's DNS and address pinning. Enforce and test a deny-by-default egress policy before enabling it. Setting `trusted_egress` does not create that policy.
- Only use media you have permission to access and save. No general promise of source availability, DRM compatibility or access to restricted media.
- The static audit resolved two issues: local test environment isolation and durable job finalization during transient database writes. [Verification](docs/verification.md) distinguishes historical Windows results, local dependency checks and the remaining Linux release gates. [Release checklist](docs/release-checklist.md) covers deployment and publication.

This is a source-only publication candidate. StreamForge is licensed under the [Apache License 2.0](LICENSE). Third-party dependencies and separately installed tools retain their own licenses. See [SECURITY.md](SECURITY.md) for private vulnerability reporting.

[Project logo](docs/assets/streamforge-logo.png) · [Project banner](docs/assets/streamforge-banner.jpg)
