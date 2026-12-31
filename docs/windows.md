# Windows setup and compatibility

Windows x64 remains supported as a secondary development and private-test path. Keep the Linux and Windows executable pins and deployment profiles separate.

## Native quick start

Install a current stable MSVC Rust toolchain, Visual Studio C++ Build Tools, and FFmpeg/ffprobe. From the project folder, an operator can build the locked release manually:

~~~powershell
cargo +stable-x86_64-pc-windows-msvc build --workspace --release --locked -j 1
.\target\release\streamforge.exe --config config\streamforge.example.toml doctor
~~~

Set a private process-only `STREAMFORGE_API_KEY` before launching the server. With trusted `ffmpeg` and `ffprobe` on PATH, run:

~~~powershell
.\target\release\streamforge.exe --config config\streamforge.example.toml serve
~~~

The default bind is loopback. Keep the SQLite and artifact directory on a local short path, private to the application. Do not copy a running server's state or overwrite its executable.

## External YouTube (private test)

Use the official [yt-dlp 2026.12.12 Windows release](https://github.com/yt-dlp/yt-dlp/releases/tag/2026.12.12). Verify the asset `yt-dlp.exe` separately from Linux, and install these local files:

| Tool | Location |
| --- | --- |
| StreamForge | `target/release/streamforge.exe`, your built release |
| yt-dlp | `.tools/yt-dlp-2026.12.12/yt-dlp.exe`; SHA-256 `4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6` |
| FFmpeg + ffprobe | `.tools/ffmpeg/ffmpeg.exe` and `.tools/ffmpeg/ffprobe.exe` |
| Node.js | Supported LTS, at least Node 22. Launcher accepts `-NodePath` for an absolute file |

The launcher needs **your** already-running loopback HTTP CONNECT proxy and explicit port. Start with a read-only local preflight; example below uses 3128 only as a placeholder:

~~~powershell
$proxyPort = 3128 # replace with your actual listener port
.\scripts\Start-StreamForgePrivateBot.ps1 -LocalTest -PreflightOnly -ProxyPort $proxyPort
.\scripts\Start-StreamForgePrivateBot.ps1 -LocalTest -ProxyPort $proxyPort
~~~

It launches the existing executable without installation or compilation. `-LocalTest` is for a trusted private chat and authorized media only. It does not create network isolation. Use `-VerifiedEgress` only after independently enforcing and testing the [egress gate](production-egress.md). See the [Telegram example](../examples/telegram_bot.md) for the bot process. Do not store API keys or bot tokens in the release tree.

## Check the already-built binary

~~~powershell
python -B tests\e2e.py --binary .\target\release\streamforge.exe
python -B tests\telegram_bot_test.py --binary .\target\release\streamforge.exe -v
~~~

Use trusted FFmpeg/ffprobe on PATH for media tests. `--skip-media` runs the API subset without media tools. The manual Windows CI job runs that API subset and the Telegram simulator without the real-media cases; the full local tests remain separate.
