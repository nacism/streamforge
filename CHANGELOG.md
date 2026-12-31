# Changelog

## Unreleased deployment candidate

- Test fixture isolation and durable terminal job finalization, reviewed after the Windows binary was built.
- Ubuntu-first systemd templates, local preflight and safer folder layout, with separate native and optional external YouTube profiles.
- Restricted source-only Docker build context and manually triggered Ubuntu/Windows verification workflow.
- Server-side API integration guide and deployment, security and publication checklists.

## 0.2.0 development baseline

- Durable SQLite jobs, authenticated REST/SSE and streamed artifacts.
- Native media handling and opt-in pinned yt-dlp adapter on supported Linux/Windows hosts.
- Compatible progressive or split-stream YouTube selection, portrait-aware quality, partial downloads and optional per-job limits with downgrade context.
- Private Telegram delivery with persisted idempotency, an upload cap and best-effort inline playback of known MP4 media.

This file describes source capabilities, not a release date or a claim that the latest candidate has passed all platform tests. See [verification](docs/verification.md).
