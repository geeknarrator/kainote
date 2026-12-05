# Kainote — Agent-Native Reading & Live Margin-Reply Companion for reMarkable 1

Replace the stock Qt software (`xochitl`) on your **reMarkable 1** with a fast Rust reading and thinking surface built around a single configurable reader bot and live handwritten margin Q&A — **works out of the box with zero API keys**:

- **5-Tab Swiss Inbox (`ALL · READING · PLANS · APPS · ARCHIVE`):** Curated reading items carry per-source pill badges (`ARXIV`, `BROOKER`, `X BOOKMARK`, `X BRIEF`), coding/research agents push plans via `kainote-daemon push` or `POST /docs`, `APPS` hosts the built-in Sketchpad plus out-of-process ink extensions (`~/.kainote/extensions/`, see [docs/extensions.md](docs/extensions.md)), and one-tap `ARCHIVE` / `RESTORE` / `DELETE` keeps the queue clean.
- **One reader bot (`[reader]`):** Pulls from RSS/Atom blogs, arXiv, and optional search/X sources on a schedule (respecting `quiet_hours`), keeps short originals (`<= 5` tablet pages) word for word, and extracts + condenses longer articles into [Kainote Markdown](docs/kainote-markdown.md) with mechanical quote, number, and ASD-STE100 length verification.
- **Live margin replies & Unlimited Sketchpad:** Handwrite a question in the margin (or circle a note with Lasso) and tap `ASK AI` to get a reply card anchored beside your ink — answered by your configured `[bots.*]` entry (e.g. local `claude` CLI) or queued for any external agent (`reply = ""`).
- **Zero-trust HMAC-SHA256 authentication & multi-endpoint failover:** Every device-to-daemon and CLI request is signed with `auth_token` (`~/.kainote/config.toml`, `0600`), failing over automatically across USB (`10.11.99.2:8787`), LAN/mDNS, and optional HTTPS (`KAINOTE_CLOUD_URL`).
- **Privacy sleep screen & dual backups:** Draws a clean lock screen before Linux `mem` suspend-to-RAM, and exports readable Markdown/SVG notes to `~/Documents/Kainote-Archive/` alongside `0600` rolling `.tar.gz` snapshots in `~/.kainote/backups/`.
- **EXPORT → what you learnt:** Tapping EXPORT in a document writes `review.md` (your highlights, margin notes, stamps and AI Q&A mapped to the source), then the `reply` bot writes `LEARNINGS.md` next to it in the archive: takeaways, open questions, follow-ups, plus your highlights quoted word for word.
- **Shareable agent handbook:** Hand [AGENT_INSTRUCTIONS.md](AGENT_INSTRUCTIONS.md) to any coding or research agent so it can push plans/articles and answer handwritten margin questions.

## Quick Start (Mac Simulator — Zero API Keys)

1. **Start the daemon with sample docs:**
   ```bash
   cargo run -p kainote-daemon -- serve --seed-demo
   ```
2. **Launch the reMarkable 1 simulator in a second terminal:**
   ```bash
   cargo run -p kainote-device
   ```
3. **Run the reader or inspect its schedule in a third terminal:**
   ```bash
   # Preview candidates, triage verdicts, and output on stdout without pushing
   cargo run -p kainote-daemon -- reader run --dry-run

   # Run due sources (or one source with --source <NAME> --limit <N>) and push to Reading
   cargo run -p kainote-daemon -- reader run

   # Check per-source last run times, next due window, and recent errors
   cargo run -p kainote-daemon -- reader status

   # Optional: link an X developer app (x_client_id in [reader]) via OAuth 2.0 PKCE for bookmarks & timeline
   cargo run -p kainote-daemon -- x login
   ```
4. **Test handwritten margin Q&A:**
   - Open any document, write a question in the margin, and tap `ASK AI` (or inspect queued questions with `kainote-daemon questions` and answer via `kainote-daemon reply <qid> "..." --agent Claude` when `reply = ""`).

## Configuration (`~/.kainote/config.toml`)

Bots are defined once under `[bots.<name>]` (`cli`, `anthropic`, `xai`, `openai`), and roles (`reply`, `sketch`, `reader.writer`, `reader.search`) reference them by name. Edits to `config.toml` are picked up on the next reader run with no daemon restart:

```toml
reply = "claude"     # set to "" to queue PendingQuestion for external agents instead
sketch = "claude"

[bots.claude]
kind = "cli"
command = ["claude", "-p", "--tools", "", "--no-session-persistence"]
timeout = "180s"

[bots.grok]
kind = "xai"
model = "grok-4"
api_key = "env:XAI_API_KEY"
search = ["x", "web"]

[reader]
writer = "claude"
search = "grok"                # optional; enables `type = "search"` sources
every = "6h"
quiet_hours = "23:00-06:30"
max_articles_per_run = 6
rewrite_over_pages = 5
condense_to_pages = 4
interests = [
  "Database internals, storage engines, query optimizers",
  "AI agents, LLM inference and reasoning research",
  "Distributed systems, Rust and systems engineering",
]
avoid = ["crypto prices", "engagement bait"]

[[reader.sources]]
type = "rss"
name = "Marc Brooker"
url = "https://brooker.co.za/blog/rss.xml"

[[reader.sources]]
type = "arxiv"
name = "arXiv"
categories = ["cs.DB", "cs.AI", "cs.SE", "cs.DC"]

[[reader.sources]]
type = "search"
name = "LSM Compaction"
query = "new papers or posts on LSM-tree compaction"
every = "24h"
```

## macOS Service & Backups

```bash
cargo build --release -p kainote-daemon
./target/release/kainote-daemon install-service

# Export to ~/Documents/Kainote-Archive/ + rolling snapshot in ~/.kainote/backups/
./target/release/kainote-daemon backup
```

Uninstall the LaunchAgent anytime with `./target/release/kainote-daemon uninstall-service`.

## Deploying to Your reMarkable 1

```bash
# Default Wi-Fi deploy (defaults to RM1_HOST=192.168.178.113)
./deploy/deploy.sh

# Deploy over USB Ethernet
./deploy/deploy.sh 10.11.99.1

# Optional: include an HTTPS cloud tunnel/relay in the failover chain
KAINOTE_CLOUD_URL=https://kainote.example.com ./deploy/deploy.sh

# Switch back to stock xochitl anytime (or hold Left+Right physical buttons)
RM1_HOST=192.168.178.113 ./deploy/rollback.sh

# One-command recovery after a stock reMarkable OS update
ssh root@192.168.178.113 /home/root/reinstall-kainote.sh
```
