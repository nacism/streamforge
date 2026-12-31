# Security

This source snapshot is a release candidate, not an assurance of a production audit or a public support commitment.

## Deployment boundaries

- Bind the API to loopback or a private interface behind an authenticated application/proxy. Avoid publishing administrative metrics, the API key, or direct file routes to anonymous clients.
- Use one private data directory per instance. Rotate leaked keys and bot tokens at their issuers. Keep source URLs, SQLite databases (including WAL), logs, downloaded media, and tool credentials private.
- Native transport validates configured origins and address policy. An external extractor is a separate process and is not constrained by native transport's checks. Require independent [network isolation](docs/production-egress.md) and a pinned administrator-controlled executable.
- Keep the service, OS, FFmpeg, Python/Node and yt-dlp supported and patched. Retest pinned changes before using them.

## Report privately

If this project is hosted in a repository with GitHub private vulnerability reporting enabled, use the **Security → Report a vulnerability** flow. Otherwise contact the repository owner privately. Please don't open a public issue with details while a fix is being assessed.

Include the version or commit, operating system, affected component, impact and a minimal safe reproduction on clearly local synthetic data. Omit tokens, API keys, signed URLs, chat content, real media and private endpoint details.
