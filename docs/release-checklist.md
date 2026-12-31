# Release checklist

This folder is a local, source-only GitHub candidate. No remote, Git history, published release or third-party executable is included. The owner selected a public repository and Apache-2.0 for StreamForge source. Keep third-party licenses and notices separate from the project license.

## Packaging and publication

- [ ] Review the generated manifest of relative paths and SHA-256 hashes against the intended source snapshot. It records file contents, not a signature or build attestation.
- [ ] Check that no operator configuration, credentials, data directory, SQLite/WAL, journal, logs, downloads, `target`, `.tools`, `.dev-tmp`, archives, local paths or Git history are included.
- [ ] Confirm the Docker context includes only the allowlisted build inputs. Compose is native-only.
- [x] Project license selected: Apache-2.0. See [LICENSE](../LICENSE).
- [ ] Check third-party dependency notices for the intended distribution; no binary license bundle is implied by listing the upstream tools.
- [ ] If publishing on GitHub, enable private vulnerability reporting and secret scanning where available. Do not upload existing runtime state.

## Verification to run before release

- [ ] On Ubuntu 24.04 LTS x86_64, build the locked workspace and run the Rust tests, native API end-to-end and mock Telegram suite. Repeat on the stated Ubuntu 26.04 LTS target. The workflow is manual `workflow_dispatch` only, with no automatic distribution.
- [ ] Run the native Ubuntu `systemd-analyze verify` check, start isolated with a fresh state/key, authenticate, submit/fetch a synthetic local fixture and test SIGTERM/restart and queue recovery. Then check actual disk, CPU and task bounds.
- [ ] Rebuild and verify a matching Windows x64 binary independently, including local FFmpeg/ffprobe media and mock Telegram tests. CI's Windows check has a quicker subset.
- [ ] If intending to deploy external YouTube, verify Linux executable provenance, Node/Python/FFmpeg, actual destination egress enforcement and subprocess quiescence. After a controlled authorized media smoke, verify a forbidden route fails and the ordinary API stays private. See [egress gate](production-egress.md).
- [ ] Only after these pass, consider a staged integration with the owning application; do not treat a simulator response as a live Telegram playback test.

Historical test evidence belongs in [verification.md](verification.md). An unrun check stays unchecked.
