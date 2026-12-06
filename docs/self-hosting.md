# Run the daemon on a Raspberry Pi, a VPS or any Linux machine

By default the daemon runs on your Mac. It also runs on any Linux machine with systemd: a Raspberry Pi at home, a VPS, a home server. The tablet only needs to reach it over HTTP or HTTPS.

> **Let an agent do it.** Open this repository in a coding agent and say *"Set up Kainote with the daemon on my Raspberry Pi"* (or *"on my VPS at kainote.example.com"*). It follows this page and stops only for things that need you: `sudo`, API keys, the tablet's password and the final yes.

## Rules for agents

Follow the rules in [AGENTS.md](../AGENTS.md) as well. In addition:

- **Ask first** for the layout (A or B below), the host's SSH address (`user@host`) and, for a VPS, the domain name. Don't guess.
- **Never print secrets.** Don't `cat` `~/.kainote/config.toml` or `~/.kainote/daemon.env`, and don't put an API key or the `auth_token` on a command line. To look at the config, use `grep -v auth_token ~/.kainote/config.toml`.
- **API keys are typed by the user.** Ask the user to add their key to `~/.kainote/daemon.env` on the host themselves (for example with `nano`).
- **`sudo` needs a yes.** Say what each `sudo` command does before running it. If `sudo` asks for a password, ask the user to run that command themselves.
- **Run every command on the machine it names.** "On the host" means over `ssh user@host '…'` or in a shell there. "On your laptop" means the computer you're working from.

## 1. Pick a layout

| | **A. All on a Raspberry Pi** | **B. Daemon on a server, tablet set up from your laptop** |
|---|---|---|
| Good for | A Pi 4 or 5 (64-bit OS) on the same Wi-Fi as the tablet | A VPS; a small Pi (Zero 2 W, Pi 3); any machine that can't SSH to the tablet |
| Where you build | Everything on the Pi | The daemon on the host, the tablet app on your laptop |
| The tablet reaches it at | `http://<pi>:8787` on your home network | `https://your.domain` (VPS) or `http://<host>:8787` (home network) |
| Deploy command | `./deploy/deploy.sh` on the Pi | `./deploy/deploy.sh --tablet-only` on your laptop |

The tablet never needs to be reachable from the host. In layout B the host can be anywhere on the internet.

## 2. Prepare the host

On the host:

```bash
uname -m; . /etc/os-release; echo "$PRETTY_NAME"; free -m | sed -n 2p; df -h ~ | tail -1
command -v systemctl git cargo cc clang
```

You need Linux with systemd (Raspberry Pi OS, Debian, Ubuntu, Fedora…) and about 2 GB of free disk. Building needs about 1 GB of RAM. On smaller machines, see "Low memory" below.

Install the build tools and fonts. This is Debian, Ubuntu and Raspberry Pi OS; use your distribution's names elsewhere:

```bash
sudo apt-get update
sudo apt-get install -y build-essential clang git curl fonts-noto-core fonts-dejavu-core
```

If `cargo` is missing, install Rust (ask the user before running an installer):

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/env"
```

Get the code and build the daemon. The first build takes about 5 minutes on a Pi 5 and 15 minutes on a Pi 4:

```bash
git clone https://github.com/geeknarrator/kainote.git ~/kainote && cd ~/kainote
cargo build --release -p kainote-daemon
```

**Low memory (1 GB or less, Pi Zero 2 W, Pi 3, small VPS):** add swap and build one crate at a time:

```bash
sudo fallocate -l 2G /swapfile && sudo chmod 600 /swapfile && sudo mkswap /swapfile && sudo swapon /swapfile
CARGO_BUILD_JOBS=1 cargo build --release -p kainote-daemon
```

## 3. Choose the AI bot

The daemon creates `~/.kainote/config.toml` on first run. To create it now, run `./target/release/kainote-daemon list` on the host.

Pick one option:

- **Anthropic API key (simplest on a server).** In `~/.kainote/config.toml` on the host, replace the whole `[bots.claude]` table with the one below. Everything that uses the `claude` bot (margin answers, Sketchpad, the reader) then uses the API.

  ```toml
  [bots.claude]
  kind = "anthropic"
  model = "claude-sonnet-5-5"
  api_key = "env:ANTHROPIC_API_KEY"
  timeout = "180s"
  ```

  The key goes in `~/.kainote/daemon.env`. `install-service` (step 4) creates that file with mode 0600 and never overwrites it; if you make it earlier yourself, `chmod 600` it. After step 4, the user adds the line `ANTHROPIC_API_KEY=…` there themselves, then restarts the daemon: `systemctl --user restart kainote-daemon`.

- **The `claude` CLI with your Claude subscription.** Keep the default `[bots.claude]`. Install the CLI on the host following [its setup page](https://docs.claude.com/en/docs/claude-code/setup), then the user runs `claude` once over SSH and logs in. The service finds it in `~/.local/bin`.

- **Another provider** (`xai`, or any OpenAI-compatible API with `kind = "openai"` and `base_url`): see [Configure](../README.md#configure). Put its key in `daemon.env` too.

While you're in `daemon.env`, set the time zone if the host isn't in yours (servers usually run on UTC). `quiet_hours` and the reader schedule use it: `TZ=Europe/Berlin`.

## 4A. Layout A: install everything from the Pi

On the Pi, in `~/kainote`:

1. Add the tablet's build target. The tablet app is built on the Pi with `clang` and the linker that ships with Rust:

   ```bash
   rustup target add armv7-unknown-linux-musleabihf
   ```

2. Give the Pi key login to the tablet. Steps 2 and 3 of [AGENTS.md](../AGENTS.md#steps) apply, run on the Pi. Use the tablet's Wi-Fi address, shown on the tablet under **Settings → Help → Copyrights and licenses → GPLv3 Compliance**. The user runs `ssh-copy-id root@<tablet-ip>` on the Pi and types the tablet's password.

3. Check, then deploy after the user says yes:

   ```bash
   ./deploy/deploy.sh --check <tablet-ip>
   ./deploy/deploy.sh <tablet-ip>
   ```

   On Linux the deploy runs `kainote-daemon install-service`, which installs a systemd user service listening on port 8787 and creates `~/.kainote/daemon.env`. The tablet is told to try `http://10.11.99.2:8787` (USB) and `http://<pi-lan-ip>:8787`.

4. Make the service start at boot and keep running after you log out (once):

   ```bash
   sudo loginctl enable-linger "$USER"
   ```

5. Give the Pi a fixed address in your router (a DHCP reservation, for example in a FRITZ!Box under **Home Network → Network**). The tablet stores the Pi's IP address at deploy time. If the address changes, run the deploy again.

Then go to [step 5](#5-verify).

## 4B. Layout B: daemon on a server, tablet set up from your laptop

### On the host: start the daemon

On a home network, listen on all interfaces:

```bash
cd ~/kainote && ./target/release/kainote-daemon install-service
sudo loginctl enable-linger "$USER"
```

On a VPS, listen only on localhost and put HTTPS in front (below):

```bash
cd ~/kainote && ./target/release/kainote-daemon install-service --bind 127.0.0.1:8787
sudo loginctl enable-linger "$USER"
```

Check it:

```bash
systemctl --user is-active kainote-daemon     # expect: active
curl -s http://127.0.0.1:8787/health          # expect: JSON with server_time
```

### On a VPS: put HTTPS in front

Every request is signed with the `auth_token`, so nobody can forge one, but plain HTTP can still be read on the way. On a VPS, always use HTTPS. [Caddy](https://caddyserver.com) gets and renews the certificate for you.

1. Point a DNS name (`A`/`AAAA` record) at the VPS, for example `kainote.example.com`.
2. Install Caddy (`sudo apt-get install -y caddy` on Debian and Ubuntu) and make `/etc/caddy/Caddyfile`:

   ```caddyfile
   kainote.example.com {
       reverse_proxy 127.0.0.1:8787
   }
   ```

   Proxy the whole domain, not a sub-path: requests are signed over their path.

3. Reload Caddy, and open only the web ports if you use a firewall:

   ```bash
   sudo systemctl reload caddy
   sudo ufw allow 80,443/tcp      # only if ufw is active; keep SSH (22) allowed too
   ```

4. From your laptop, `curl -s https://kainote.example.com/health` should return JSON.

Don't open port 8787 itself to the internet.

### On your laptop: install the tablet app

On your laptop, in a clone of this repository, with the tablet connected (USB or Wi-Fi) and key login to it working ([AGENTS.md](../AGENTS.md#steps), steps 1–3). You also need key login from the laptop to the host (`ssh-copy-id user@host`).

```bash
export KAINOTE_DAEMON_SSH=user@host                                # where the daemon runs
export KAINOTE_SERVER_OVERRIDE=https://kainote.example.com          # VPS
# export KAINOTE_SERVER_OVERRIDE=http://raspberrypi.local:8787,http://192.168.1.20:8787   # home network
./deploy/deploy.sh --tablet-only --check            # add the tablet's IP if not on USB
./deploy/deploy.sh --tablet-only                    # after the user says yes
```

`--tablet-only` builds only the tablet app. It reads the `auth_token` from the host over SSH without printing it, and tells the tablet to use exactly the URLs in `KAINOTE_SERVER_OVERRIDE`, in order. On a home network, list the host's fixed IP as well as its `.local` name, in case the tablet can't resolve `.local`.

## 5. Verify

On the host:

```bash
systemctl --user is-active kainote-daemon
./target/release/kainote-daemon push README.md --category plan --title "Hello from Kainote"
```

Ask the user to confirm that "Hello from Kainote" appears in the **PLANS** tab within about 10 seconds. To check the AI, they write a question in a margin and tap **ASK AI**.

## Day to day

Commands like `push`, `list`, `questions` and `reader run` work on the daemon's own data, so run them **on the host**. From your laptop, over SSH:

```bash
ssh user@host '~/kainote/target/release/kainote-daemon push - --category plan --title "My plan"' < plan.md
ssh user@host '~/kainote/target/release/kainote-daemon reader status'
```

| To | Run on the host |
|---|---|
| See logs | `journalctl --user -u kainote-daemon -f` |
| Restart (after editing `daemon.env`) | `systemctl --user restart kainote-daemon` |
| Update | `cd ~/kainote && git pull && cargo build --release -p kainote-daemon && systemctl --user restart kainote-daemon` |
| Stop and remove the service | `./target/release/kainote-daemon uninstall-service` |
| Move the tablet to another daemon | Run the deploy (A) or `--tablet-only` deploy (B) again with the new URLs |

Exports (**EXPORT** on the tablet) and backups are written on the host, in `~/Documents/Kainote-Archive/` and `~/.kainote/backups/`. Change the first with `backup_vault_dir` in `config.toml`.

**X sources:** `kainote-daemon x login` opens a browser for X's sign-in and waits on `127.0.0.1:8788`. On a host with no screen, forward that port from your laptop first (`ssh -L 8788:127.0.0.1:8788 user@host`), run `x login` in that SSH session, and open the link it prints on your laptop.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| `install-service` printed "Start it with: systemctl --user …" | No user systemd session (for example in `su` or `sudo -u`). Log in over SSH as that user directly and run `install-service` again. |
| Daemon stops when you log out, or doesn't start at boot | Run `sudo loginctl enable-linger $USER` once. |
| `linker 'cc' not found` or `failed to run custom build command for ring` | Build tools are missing: `sudo apt-get install -y build-essential clang`. |
| Build killed or `signal: 9` | Out of memory. Add swap and use `CARGO_BUILD_JOBS=1` (step 2). |
| Tablet says it can't reach the computer | From the laptop, `curl <url>/health` for each URL in `KAINOTE_SERVER_OVERRIDE`. On a Pi, check its IP didn't change. On a VPS, check DNS, Caddy (`journalctl -u caddy`) and the firewall. |
| `--tablet-only` says no `auth_token` on the host | The daemon hasn't run there yet. Run `./target/release/kainote-daemon list` on the host, or `install-service`. |
| Margin answers say no bot is configured, or the bot fails | `journalctl --user -u kainote-daemon -n 50`. Check the key is in `daemon.env` and the service was restarted, or that `claude` is logged in on the host. |
| Reader runs at the wrong times | Set `TZ=…` in `daemon.env` and restart. |
| Layout A: building the tablet app on the Pi fails in `ring`, `ar` or the linker | Use LLVM's archiver: `sudo apt-get install -y llvm`, then `export AR_armv7_unknown_linux_musleabihf=llvm-ar` and deploy again. Or build the tablet app on your laptop instead (layout B's `--tablet-only`, pointing at the Pi). |
