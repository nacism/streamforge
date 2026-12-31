# Deploy on Ubuntu with systemd

The primary baseline for this source candidate is **Ubuntu 24.04 LTS x86_64**. Ubuntu 26.04 LTS x86_64 is a second verification target. These templates have no live secrets and do not install or activate anything by themselves. See [verification](../../docs/verification.md) for what has actually been checked.

## 1. Prepare and validate the native binary

Install a current stable Rust toolchain from [rustup](https://rustup.rs/) for your build account, not the service user. From the project root, on the intended Ubuntu release:

~~~bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends build-essential pkg-config libssl-dev ca-certificates ffmpeg python3 curl jq
cargo +stable build --workspace --release --locked
python3 -B tests/e2e.py --binary target/release/streamforge
python3 -B tests/telegram_bot_test.py --binary target/release/streamforge -v
~~~

These are operator-run commands. Build on a matching Ubuntu target to avoid glibc/OpenSSL incompatibilities. The tests use isolated local fixtures and a mock Telegram endpoint, not real bot credentials. A pass here is not certification of external YouTube or production networking.

## 2. Install a private native service

The following example assumes a new install. If an instance already exists, [drain it and take a backup](../../docs/deploy.md#state-updates-rollback) before replacing the config or binary. Do not copy data or credentials into the source folder.

~~~bash
getent passwd streamforge >/dev/null ||
  sudo useradd --system --user-group --home-dir /var/lib/streamforge --shell /usr/sbin/nologin streamforge

sudo install -d -o root -g root -m 0755 /opt/streamforge /opt/streamforge/bin
sudo install -d -o root -g streamforge -m 0750 /etc/streamforge
sudo install -d -o root -g root -m 0700 /etc/streamforge/credentials
sudo install -o root -g root -m 0755 target/release/streamforge /opt/streamforge/bin/streamforge
sudo install -o root -g root -m 0644 deploy/ubuntu/service.py /opt/streamforge/bin/service.py
sudo install -o root -g streamforge -m 0640 deploy/ubuntu/streamforge.toml.example /etc/streamforge/config.toml
sudo install -o root -g root -m 0644 deploy/ubuntu/streamforge.service /etc/systemd/system/streamforge.service
~~~

The service account has no shell. systemd creates `/var/lib/streamforge` with mode 0700 and provides a private credential mount. Generate the single default tenant key once (this refuses to overwrite an existing key and prints nothing):

~~~bash
sudo /usr/bin/python3 -I -B - <<'PY'
import os
import secrets

path = "/etc/streamforge/credentials/api-key"
fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
with os.fdopen(fd, "w", encoding="ascii") as output:
    output.write(secrets.token_urlsafe(32) + "\n")
PY
~~~

The wrapper reads the key from `LoadCredential` and passes it only as a process environment value to the service, never in an argument. Additional distinct tenant keys may be managed in the administrator-owned private TOML; do not reuse the app key for an admin tenant. The wrapper drops ambient `STREAMFORGE_*` and proxy overrides, so use the installed configuration instead of editing the unit's environment.

~~~bash
sudo systemd-analyze verify /etc/systemd/system/streamforge.service
sudo systemctl daemon-reload
sudo systemctl start streamforge
curl -fsS http://127.0.0.1:8080/readyz
~~~

If startup fails, inspect `sudo journalctl -u streamforge -n 50 --no-pager` privately. Local preflight checks the actual config, tool files/modes, permissions and `doctor`; it does not fetch any provider media. After a successful local smoke and deployment checks, enable at boot with `sudo systemctl enable streamforge` if desired. Keep backup and state outside the checkout. The unit reserves CPU/memory/task limits for a small deployment; tune them and the real writable disk budget for your workload. Linux process-family cleanup is enforced by systemd on stop in addition to the application's graceful deadline; verify lifecycle behavior on the target, especially with external jobs.

## 3. Optional: enable external YouTube

Native is the default and does not need these dependencies. Choose external only for an authorized use case and after running the [network acceptance checks](../../docs/production-egress.md). Do not use the Windows tool or proxy profile.

| Dependency | Ubuntu external profile |
| --- | --- |
| Python | Python 3.11+ at `/usr/bin/python3`, including the version used by yt-dlp |
| yt-dlp | Official Unix zipimport artifact **`yt-dlp`**, release `2026.12.12`, SHA-256 `64dc23fcd1838b1c085d20b4e60c63add7d8847f93348f58f28dc91ddf9a07cf` |
| Node.js | Supported official LTS; Node 24 LTS recommended, minimum Node 22 |
| FFmpeg | Regular absolute `/usr/bin/ffmpeg` and `/usr/bin/ffprobe` from the same directory |

The Unix zipimport artifact bundles the expected EJS scripts and does not require the Linux PyInstaller standalone variant. The adapter does not fetch remote components. Use trusted executable files, not symlinks. Node's JIT must be allowed to execute; do not add exploit mitigations that disable it without platform validation.

Download the exact pinned file from the [upstream immutable release](https://github.com/yt-dlp/yt-dlp/releases/tag/2026.12.12) to a **private, unprivileged work directory**, verify it first, then install it:

~~~bash
(
  set -euo pipefail
  umask 077
  work="$(mktemp -d)"
  trap 'rm -f -- "$work/yt-dlp"; rmdir -- "$work"' EXIT
  cd "$work"
  curl -fLSs --proto '=https' --proto-redir '=https' \
    https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp -o yt-dlp
  printf '%s  %s\n' '64dc23fcd1838b1c085d20b4e60c63add7d8847f93348f58f28dc91ddf9a07cf' yt-dlp |
    sha256sum --strict -c -
  sudo install -d -o root -g root -m 0755 /opt/streamforge/tools/yt-dlp-2026.12.12
  sudo install -o root -g root -m 0755 yt-dlp /opt/streamforge/tools/yt-dlp-2026.12.12/yt-dlp
)
~~~

Choose an exact maintained Node LTS release from the [Node.js download archive](https://nodejs.org/en/download/archive). Use the matching official Linux x64 package and [verify its signed checksums](https://github.com/nodejs/node#verifying-binaries) in a private staging directory. Record the version and checksum in your deployment inventory. Only after verification, install the archive's `bin/node` as a regular executable at `/opt/streamforge/tools/node/bin/node` (or set the actual absolute file in your operator configuration) and retain the upstream notices. No upstream tools are bundled here.

Set up and verify the external-only deny-by-default boundary before switching profiles. Keep native running until the new network policy and tool files are ready, then drain and stop the native instance. Copy `streamforge-external.toml.example` to the installed config, set the verified operator-owned proxy endpoint and only then set `trusted_egress = true` in the installed copy. **Do not commit the acknowledgment.** The service preflight checks the pinned tool and probes the local proxy listener, but it does not prove the firewall/CONNECT policy. Run an authorized real queue → fetch smoke on the host after startup. Revert to the native profile and the applicable backup if validation fails; there is no automatic external-to-native fallback.

## Optional private Telegram client

It is a separate process and tenant client, not part of this unit. Use a separate unprivileged account, private persistent journal, proper network access to Telegram and a private process credential or prompt. Do not put Telegram credentials in the StreamForge unit. Running one test client in an interactive **Bash** shell:

~~~bash
export STREAMFORGE_SERVER=http://127.0.0.1:8080
read -rsp 'StreamForge API key: ' STREAMFORGE_API_KEY; printf '\n'
read -rsp 'Test bot token: ' TELEGRAM_BOT_TOKEN; printf '\n'
read -rp 'Your numeric Telegram user ID: ' TELEGRAM_ALLOWED_USER_ID
export STREAMFORGE_API_KEY TELEGRAM_BOT_TOKEN TELEGRAM_ALLOWED_USER_ID
python3 -B examples/telegram_bot.py
unset STREAMFORGE_API_KEY TELEGRAM_BOT_TOKEN TELEGRAM_ALLOWED_USER_ID
~~~

See [bot operation and recovery](../../examples/telegram_bot.md). Do not add a background poller alongside an existing client or webhook.
