# Verification record

Verification is separate from target support. The release design is Ubuntu-first, but the latest source candidate has not yet been built or deployed on Ubuntu. The manual workflow was not dispatched. No local or cloud Rust/container build was started for this export.

| Evidence | What it establishes | What it does not establish |
| --- | --- | --- |
| Earlier Linux builds and local native fixtures | The earlier native baseline ran on Linux with synthetic HTTP, HLS/DASH and FFmpeg fixtures | Latest source behavior, Ubuntu systemd deployment, or the Linux external adapter |
| Windows 0.2.0 user-built binary | Real external downloads of an authorized silent fixture: uncapped 480p (1,186,982 bytes); a 1.3 MB cap kept 480p (874,878 bytes); a 490,000-byte cap selected 360p (227,926 bytes), with the downgrade reason retained across restart. Both combined and split audio/video outputs were decoded. | All sources work, or latest audit changes are in that executable |
| Windows real private bot reports | The user received a 1440×2560 portrait MP4 as a file, and inline 720p landscape/portrait video; the 720p landscape reply explained the verified size-budget downgrade. | Live 4K or universal inline playback of VP9-in-MP4 |
| Windows local simulator and API E2E after the client audit | Native API 9/9 groups and Telegram 38/38 with the already-built binary. Synthetic 1440p VP9/AAC reached mock sendVideo with unchanged bytes; explicit rejection switched to a document, uncertain upload did not. Fake poisoned environment overrides did not create an alternate data directory. | Live Telegram codec acceptance, new Rust audit fixes, or Linux runtime coverage |
| Linux dependency probe | Official yt-dlp 2026.12.12 Unix zipimport artifact, 3,080,686 bytes, matched the published SHA-256. It ran under an adapter-like clean environment with Python 3.13/Node 24 on Debian 13; a loopback metadata probe observed bundled EJS 0.9.0 with no runtime symlinks. | Full StreamForge on Ubuntu, systemd restrictions, actual destination isolation, or live Linux YouTube |

Read [Ubuntu deployment](../deploy/ubuntu/README.md) and follow the [release checklist](release-checklist.md) for source build, local synthetic tests and runtime acceptance on the target. For a known matching executable the Python suites can run without requesting a build:

~~~bash
python3 -B tests/e2e.py --binary target/release/streamforge
python3 -B tests/telegram_bot_test.py --binary target/release/streamforge -v
~~~

There are no real Telegram tokens or external media in these suites. If a target is unverified, record the gap rather than extrapolating from a working Windows build or the standalone dependency probe.

## Static audit and new fixes

The current-source review covered the Rust core, persistent worker/SQLite state, network and artifact boundaries, API/CLI, client examples and the deployment profile. No P0/P1 issue was identified within that static review; this is not a security certification or proof of platform behavior.

- **Fixture isolation:** local test processes no longer accept unrelated operator StreamForge overrides. The existing Windows executable passed 9/9 native E2E groups and the updated Telegram suite passed 38/38, including fake poisoned environment inputs.
- **Durable finalization:** the reviewed Rust patch retains a job's outcome while terminal database writes are retried, lowers readiness on persistent write errors, and handles bounded shutdown/startup recovery. The exact SQL update and trigger behavior were checked in an in-memory SQLite fixture. New Rust regression tests are included as source, **not executed**. The previously built executable predates this Rust change.

The release candidate contains both reviewed fixes. All current Rust and Linux execution gates remain [unchecked](release-checklist.md) until an operator verifies a matching build.
