# Private Telegram bot

One bot, one allowlisted Telegram user, one private chat. The example uses Python 3.10+ and the existing StreamForge API. No package install or Rust rebuild is needed.

1. Start StreamForge in another terminal. Keep its API on loopback or use a trusted HTTPS origin. For YouTube, use the verified external backend configuration. The bot itself does not change networking or media selection.
2. In a separate PowerShell, from the project directory:

~~~powershell
$env:STREAMFORGE_SERVER = 'http://127.0.0.1:8080'
$secret = Read-Host 'StreamForge API key' -AsSecureString
$env:STREAMFORGE_API_KEY = [System.Net.NetworkCredential]::new('', $secret).Password
$secret = Read-Host 'Test bot token' -AsSecureString
$env:TELEGRAM_BOT_TOKEN = [System.Net.NetworkCredential]::new('', $secret).Password
Remove-Variable secret
$env:TELEGRAM_ALLOWED_USER_ID = Read-Host 'Your numeric Telegram user ID'
python -B examples\telegram_bot.py
~~~

Do not paste token/key into chat, a script, a command argument, or source control. Set the same API key as on the server. For a test bot, do not run a second poller or configure a webhook at the same time; the example does not remove a webhook for you.

3. In a private DM with the test bot, send /start, then /download URL for media you have permission to download. The bot returns a job ID and sends the file when it is ready. New requests ask StreamForge for MP4 output so it can merge compatible video and audio tracks, with max_output_bytes set to the bot's configured upload limit. The server chooses the highest compatible quality (including 1440p/2160p when available and within the effective budget). For higher sources with reported sizes over the budget or unknown sizes, the caption and /status explain the server's lower selection without claiming a higher file was downloaded. The bot does not guarantee a particular resolution for every URL. API/Next.js requests without max_output_bytes are not subject to the bot-specific cap; ordinary server safety limits still apply. The bot first tries [sendVideo](https://core.telegram.org/bots/api#sendvideo) for a verified MP4 with known video and audio codecs, including H.264 and VP9. It uploads the original bytes without re-encoding. Inline playback for codecs other than H.264 depends on Telegram and the receiving client. Unknown or incompatible containers go directly as documents. If Telegram explicitly rejects a video format, the bot queues one change to document delivery and labels the fallback in the caption. It never switches methods after an uncertain upload, and a document already confirmed by Telegram is not sent again. The caption and /status show the actual artifact byte size once known, and video dimensions from a verified probe if available, otherwise clearly labelled selected source dimensions. Earlier source-size metadata is provisional and not the final muxed size.

- /jobs lists the most recent jobs and unconfirmed submissions; /status JOB_UUID shows queue and delivery state.
- If a queue request loses its response, the bot retries with the same request key and original request body for up to an hour. The upgrade preserves URL-only and MP4-only submission bodies for older journal intents, including ones whose first attempt is still unconfirmed. New intents persist their MP4 output and numeric byte budget at acceptance, so changing the bot upload limit later cannot change an idempotent retry's body. The upload guard still enforces the current configured limit. Use /resume SUBMISSION_ID for a paused submission within 24 hours, or /forget SUBMISSION_ID to stop retrying it locally. Neither creates a new request key or cancels an unknown server job. Keep StreamForge job history for more than 24 hours (the default is seven days) and keep its database; otherwise idempotency cannot survive a restart or purge.
- /cancel JOB_UUID stops pending delivery and asks the service to cancel the job. Once an upload has started it cannot safely be recalled.
- /get JOB_UUID manually retries a paused or rejected delivery. If delivery is uncertain after a timeout or restart, check the chat first: resending can produce a duplicate.
- The [Telegram cloud Bot API](https://core.telegram.org/bots/api#sending-files) allows multipart uploads up to 50 MB. This example caps the file at 49,000,000 bytes (set TELEGRAM_UPLOAD_LIMIT_BYTES to 1,024 through 49,000,000 bytes to override). It does not silently lower quality or transcode an oversize file. Use the existing StreamForge CLI fetch with the job UUID for a local copy before server TTL expires.
- The bot only uses authorized private chat IDs. It does not send the API key or a private StreamForge download URL to Telegram. No redirects are followed. StreamForge requests do not use ambient proxies. If Telegram itself needs a proxy, TELEGRAM_HTTP_PROXY can name a trusted literal loopback HTTP proxy with a port; it is separate from the server's YouTube proxy.
- One worker sends files sequentially; commands and Telegram update polling use independent loops. At most four deliveries are active. A local SQLite journal resumes pending jobs and prevents automatic resends after an ambiguous upload. Metadata and media transfer are bounded; temporary file handles are closed after each attempt.
- The journal lives in the current user's local application data (on Windows, %LOCALAPPDATA%\StreamForge\telegram\BOT_ID). To override it, set TELEGRAM_STATE_DIR to a private, persistent local directory. Keep it separate per bot/operator/server and exclude it from backups shared with others. It contains job IDs and not-yet-submitted URLs but no API keys or bot tokens. Do not delete the journal to retry a send.

Local validation, without a Telegram token or external media:

~~~powershell
python -B tests\telegram_bot_test.py
python -B tests\telegram_bot_test.py --binary .\target\release\streamforge.exe
~~~

The second command uses the existing executable and local FFmpeg/ffprobe; it does not compile anything. It exercises local StreamForge queue/fetch with a synthetic silent MP4 and mock Telegram upload, and checks that a synthetic 1440x2560 VP9/AAC MP4 reaches sendVideo unchanged. Mock tests cover definite format rejection, durable document fallback, and no resending after an uncertain upload. With a pre-budget executable, append --legacy-binary to exercise compatibility with a persisted MP4-only intent; the default E2E exercises the new budgeted request and requires an updated binary. This flag is a local test mode only, not a production fallback. A live private Telegram DM still requires the operator's test bot and remains a separate check.
