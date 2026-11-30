# Kainote — Zero-Key, Agent-Native Reading & Live Inline-Reply Companion for reMarkable 1

Replace the sluggish stock Qt software (`xochitl`) on your **reMarkable 1** with a fast Rust reading and thinking surface built for independent AI agents — **zero API keys required**:

- **Independent agents push content directly to your e-ink Inbox** (`ALL | PLANS | X FEED | PAPERS & BLOGS`) via watched folders (`~/.kainote/inbox/{plans,x_feed,articles}/`), `POST /docs`, or `kainote-daemon push <file-or-url>`. The device auto-refreshes its Inbox every 8 seconds.
- **Seamless real-time inline margin replies:** Handwrite a question or circle a paragraph anywhere on a page and pause ~2 seconds. Kainote crops your red-ink handwriting + paragraph context into the **Agent Question Queue** (or runs your already-logged-in local `claude` / `gemini` CLI) and renders the agent's reply **right underneath your handwriting** via a localized partial e-ink refresh — no full-screen flash, no API keys needed.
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
   - Open any doc in the simulator, draw a question in the right margin with left-click drag, and pause ~2s — you'll see `Waiting for agent... (<qid>)` right underneath your writing.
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

## Keeping the Daemon Always Running on macOS

```bash
cargo build --release -p kainote-daemon
./target/release/kainote-daemon install-service
```

Uninstall anytime with `./target/release/kainote-daemon uninstall-service`.

## Deploying to Your reMarkable 1 (Non-Destructive)

```bash
# Cross-compile static ARMv7 musl binary and swap from xochitl -> kainote
RM1_HOST=10.11.99.1 KAINOTE_SERVER=http://10.11.99.2:8787 ./deploy/deploy.sh

# Switch back to stock xochitl anytime (or simply reboot)
RM1_HOST=10.11.99.1 ./deploy/rollback.sh
```
