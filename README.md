# Kainote — Zero-Key, Agent-Native Reading & Live Inline-Reply Companion for reMarkable 1

Replace the sluggish stock Qt software (`xochitl`) on your **reMarkable 1** with a fast Rust reading and thinking surface built for independent AI agents — **zero API keys required**:

- **5-Tab Agentic Inbox (`ALL | PLANS | X FEED | PAPERS & BLOGS | ARCHIVE`):** Independent agents push content directly via watched folders (`~/.kainote/inbox/{plans,x_feed,articles}/`), `POST /docs`, or `kainote-daemon push <file-or-url>`. Archive items with one tap and use the `ARCHIVE` tab to triage (`Restore` back to Inbox or permanently `Delete`).
- **Seamless real-time inline margin replies & 1-tap `Undo`:** Handwrite a question or circle a paragraph anywhere on a page and pause ~2 seconds. Kainote crops your red-ink handwriting + paragraph context into the **Agent Question Queue** (or runs your already-logged-in local `claude` / `gemini` CLI) and renders the agent's reply **right underneath your handwriting** via a localized partial e-ink refresh — with instant 1-tap `Undo` on both the Reader and Sketchpad.
- **Zero-trust HMAC-SHA256 authentication:** Every device-to-daemon and CLI request is signed with a shared secret (`auth_token` in `~/.kainote/config.toml`), with timestamp skew verification to prevent replay attacks and `/etc/kainote.env` (`0600`) provisioning on the tablet so tokens never appear in `ps` arguments or world-readable unit files.
- **Multi-endpoint USB -> Wi-Fi -> Cloud failover:** Automatically probes USB Ethernet (`http://10.11.99.2:8787`), mDNS/router hostname (`http://Mac.fritz.box:8787`), your Mac's detected LAN IP, and an optional HTTPS cloud endpoint (`KAINOTE_CLOUD_URL`) seamlessly as you unplug or roam.
- **Privacy sleep screen & suspend-to-RAM:** Pressing the hardware Power button or leaving the tablet idle for 20 minutes draws a clean privacy lock screen (hiding open notes and plans) before entering low-power Linux `mem` suspend-to-RAM; pressing Power wakes immediately back to your page.
- **Dual human-readable + snapshot backups:** Continuously exports readable Markdown notes + annotations and Sketchpad `.svg` drawings into `~/Documents/Kainote-Archive/`, alongside rolling `.tar.gz` state snapshots in `~/.kainote/backups/` (and on-demand via `kainote-daemon backup`).
- **Built-in free public feeds:** Automatically pulls **arXiv** (`cs.DB`, `cs.AI`, `cs.SE`, `cs.DC`) and curated **RSS/Atom engineering blogs** (Kleppmann, Brooker, Phil Eaton, Dan Luu, Lil'Log, Simon Willison — editable in `~/.kainote/config.toml`).
- **Shareable agent handbook:** Hand [AGENT_INSTRUCTIONS.md](AGENT_INSTRUCTIONS.md) to any coding, research, or Grok agent so it knows how to push documents and answer your handwritten margin notes live.

## Quick Start (Mac Simulator — Zero API Keys)

1. **Start the daemon with sample docs (Plan, X Briefing, DB/AI Paper, Sketchpad):**
   ```bash
   cargo run -p kainote-daemon -- serve --seed-demo
   ```
2. **Launch the reMarkable 1 simulator in a second terminal:**
   ```bash
   cargo run -p kainote-device
   ```
3. **Test the live inline agent-reply loop in a third terminal:**
   - Open any doc in the simulator, draw a question in the right margin with left-click drag, and pause ~2s — you'll see `Waiting for agent... (<qid>)` right underneath your writing (or tap `Undo` in the top bar to revert the last stroke).
   - Check the pending question (and inspect its crimson-ink crop PNG!):
     ```bash
     cargo run -q -p kainote-daemon -- questions
     ```
   - Post an inline reply (as any agent would) and watch it appear **live right below your handwriting** in the simulator within ~1 second:
     ```bash
     cargo run -q -p kainote-daemon -- reply <qid> "RocksDB uses leveled compaction by default to keep space amp around 1.1x." --agent Claude
     ```

## Fully Automatic Zero-Key Replies via Local CLI (Optional)

If you already have an authenticated CLI like `claude` or `gemini` installed on your Mac and want unattended inline replies without running a separate watcher agent, edit `~/.kainote/config.toml`:

```toml
[reply]
provider = "command"
command_badge = "CLAUDE"
command = 'claude -p "$KAINOTE_PROMPT (inspect handwritten red-ink image at $KAINOTE_CROP_PATH)"'
```

*(Changes to `~/.kainote/config.toml` take effect immediately without restarting the daemon!)*

## Keeping the Daemon Always Running on macOS & Backups

```bash
cargo build --release -p kainote-daemon
./target/release/kainote-daemon install-service

# Trigger an immediate export to ~/Documents/Kainote-Archive/ + rolling snapshot in ~/.kainote/backups/
./target/release/kainote-daemon backup
```

- **Human-readable archive (`~/Documents/Kainote-Archive/`):** Markdown documents with inline Q&A threads plus full-resolution Sketchpad `.svg` drawings.
- **Rolling snapshots (`~/.kainote/backups/`):** Timestamped `.tar.gz` archives of `~/.kainote/` state with automatic retention pruning.
- Uninstall the macOS LaunchAgent anytime with `./target/release/kainote-daemon uninstall-service`.

## Deploying to Your reMarkable 1 (Unified Deploy & Security)

`./deploy/deploy.sh` builds and reloads the host `kainote-daemon` (ensuring `~/.kainote/config.toml` has a 256-bit `auth_token`), auto-discovers your Mac's failover endpoints (`http://10.11.99.2:8787`, `http://Mac.fritz.box:8787`, LAN IP, and optional `KAINOTE_CLOUD_URL`), cross-compiles the static `armv7-unknown-linux-musleabihf` device binary, and provisions `/etc/kainote.env` (`0600`, loaded via `EnvironmentFile=-/etc/kainote.env`) plus persistent recovery files in `/home/root/.kainote-persist/`:

```bash
# Default Wi-Fi deploy (defaults to RM1_HOST=192.168.178.113)
./deploy/deploy.sh

# Deploy over USB Ethernet (positional arg or RM1_HOST env var)
./deploy/deploy.sh 10.11.99.1

# Optional: include an HTTPS cloud tunnel/relay in the failover chain
KAINOTE_CLOUD_URL=https://kainote.example.com ./deploy/deploy.sh

# Switch back to stock xochitl anytime (or hold Left+Right physical buttons)
RM1_HOST=192.168.178.113 ./deploy/rollback.sh
```

## One-Command Recovery After Stock reMarkable OS Updates

Stock reMarkable OS updates overwrite the root partition (`/etc/systemd/system` and `/etc/kainote.env`) while preserving `/home/root` on a separate partition. Because `deploy.sh` stages your `kainote.env` (`0600`) and systemd unit files inside `/home/root/.kainote-persist/`, restoring Kainote after any stock firmware update takes a single command:

```bash
ssh root@192.168.178.113 /home/root/reinstall-kainote.sh
```
