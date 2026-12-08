# Kainote

**Turn a reMarkable 1 or Kindle Paperwhite 3 into an AI reading tablet.** Your computer finds good articles and papers, lays them out for e-ink, and sends them to the tablet. You read, write a question in the margin, and an AI answer appears next to your handwriting.

<p align="center">
  <img src="docs/images/page.png" width="420" alt="A Kainote page on the reMarkable 1: title, key points, a diagram, a quote and a table, in black and white">
  <br><sub>A real page, rendered by Kainote at the tablet's 1404 × 1872 resolution.</sub>
</p>

- **A reading list that fills itself.** RSS feeds, arXiv, topic searches, and optionally your X bookmarks and timeline. Short articles arrive word for word. Long ones are condensed, and every key detail and important quote is checked to still be there.
- **Ask in the margin.** Write a question next to a paragraph, tap **ASK AI**, and the answer appears beside your ink.
- **Keep what you learnt.** Tap **EXPORT** for a Markdown file of your highlights, notes and AI answers, plus a short "what I learnt" summary.
- **Your agents can write to you.** Coding and research agents push plans and reports to the tablet, and read your handwritten review back.

## How it works

```mermaid
flowchart LR
  subgraph Computer["Your computer (macOS, or Linux: Raspberry Pi, VPS)"]
    D["kainote-daemon<br/>reader · layout · AI · storage"]
    AI["AI bot of your choice<br/>claude CLI · Anthropic · xAI · OpenAI-compatible"]
    D <--> AI
  end
  WEB["RSS · arXiv · web · X"] --> D
  AG["Your agents<br/>(push plans, read reviews)"] <--> D
  D <-- "pages, ink, questions<br/>USB or Wi-Fi" --> T["reMarkable 1 / Kindle PW3<br/>kainote-device"]
```

The tablet is a thin, fast client: it draws pages and captures ink. Everything else (fetching, layout, AI, storage) runs on your computer, in `~/.kainote/`.

## Set it up

Kainote supports two e-ink devices, each with its own setup flow:

- **reMarkable 1** (`1404 × 1872`, EMR stylus) — follow the steps below.
- **Kindle Paperwhite 3 (7th Gen)** (`1072 × 1448`, jailbroken, capacitive stylus + frontlight) — see the dedicated guide in [deploy/kindle/README.md](deploy/kindle/README.md). It also covers the overlay, which lets you write on, and Ask AI about, pages of the Kindle's own books.

### reMarkable 1

You need:

- a **reMarkable 1** (not the reMarkable 2 or Paper Pro) and its USB cable
- a **Mac** with [Rust](https://rustup.rs) and the Xcode command line tools (`xcode-select --install`), or a **Linux machine** for the daemon: a Raspberry Pi, a VPS or a home server (see [Run it on a Raspberry Pi or a VPS](#run-it-on-a-raspberry-pi-or-a-vps))
- for AI features, the [`claude` CLI](https://docs.claude.com/en/docs/claude-code/setup), logged in, or an API key for another provider (see [Configure](#configure))

> **Let an agent do it.** Open this repository in a coding agent (Claude Code, Codex, Cursor, …) and say *"Set up Kainote on my reMarkable 1."* It follows [AGENTS.md](AGENTS.md) and stops to ask you for the two things only you can do: typing the tablet's password once, and saying yes before it replaces the tablet's software.

#### 1. Connect your reMarkable

1. Plug the tablet into your Mac with USB and unlock it. Over USB the tablet is always at **`10.11.99.1`** and your Mac is `10.11.99.2`.
2. Find the tablet's root password: on the tablet, open **Settings → Help → Copyrights and licenses** (on some firmware: **General → Help → About → Copyrights and licenses**). The password and the tablet's IP addresses are under **GPLv3 Compliance** at the bottom.
3. Let your Mac log in with a key instead of the password. Run this once and type the password when asked:

   ```bash
   ssh-copy-id root@10.11.99.1
   ```

   No SSH key yet? Run `ssh-keygen -t ed25519` first.

#### 2. Check everything

```bash
git clone https://github.com/geeknarrator/kainote.git && cd kainote
rustup target add armv7-unknown-linux-musleabihf
./deploy/deploy.sh --check
```

`--check` changes nothing. It confirms your tools, the SSH login, that the device really is a reMarkable 1, its firmware, and free space. Fix anything marked `FAIL`, then run it again.

#### 3. Install

```bash
./deploy/deploy.sh
```

This builds both programs. It starts the daemon on your Mac (it then starts at every login) and installs Kainote on the tablet. When it finishes, the tablet shows Kainote.

macOS may ask whether `kainote-daemon` may accept incoming network connections. Click **Allow**, or the tablet can't reach it over Wi-Fi.

To deploy over Wi-Fi instead of USB, pass the tablet's address: `./deploy/deploy.sh 192.168.1.50`.

#### Undo

| You want to | Run |
|---|---|
| Switch between Kainote and the stock software for a moment | Hold the **Left + Right** buttons on the tablet |
| Go back to the stock software for good | `./deploy/rollback.sh` |
| Put Kainote back after a reMarkable OS update | `ssh root@10.11.99.1 /home/root/reinstall-kainote.sh` |
| Stop the daemon on your Mac or Linux host | `./target/release/kainote-daemon uninstall-service` |

Your stock notebooks are never touched. Kainote only stops the stock app while it runs.

### Run it on a Raspberry Pi or a VPS

The daemon also runs on Linux with systemd, so your Mac doesn't have to stay on. [docs/self-hosting.md](docs/self-hosting.md) covers two layouts, written so a coding agent can follow it step by step:

- **All on a Raspberry Pi** (Pi 4 or 5) on your home Wi-Fi: run `./deploy/deploy.sh <tablet-ip>` on the Pi.
- **Daemon on a server** (a VPS behind HTTPS, or a smaller Pi): start it with `kainote-daemon install-service`, then set up the tablet from your laptop with `./deploy/deploy.sh --tablet-only`.

Say *"Set up Kainote with the daemon on my Raspberry Pi"* (or *"on my VPS"*) to a coding agent in this repository.

## Use it

| On the tablet | What happens |
|---|---|
| **READING · PLANS · APPS · ARCHIVE** tabs | Your reading list, documents from agents, apps (Sketchpad, extensions), and filed items |
| Pen in the margin, then **ASK AI** | The AI reads your handwriting and the paragraph, and answers beside it |
| Stamps: **?**, **!**, **\***, **→** | Mark a question, key point, bookmark, or follow-up |
| **EXPORT** | Writes your notes to `~/Documents/Kainote-Archive/` with a "what I learnt" summary |
| **Contents** (list icon on the rail) | Chapters and sections with their page numbers; tap one to go there |
| **Search** (magnifier on the rail) | Write a word or phrase by hand; the AI reads it and you get every page that mentions it, code and figures included |
| The page counter (**12 / 517**) | Go to a page number, the first or last page, or back to where you jumped from |
| Reopening a document | It opens on the page you last read |
| Refresh | Runs the reader now instead of waiting for the schedule |

From your Mac:

```bash
kainote-daemon push notes.md --category plan          # send any Markdown file
kainote-daemon push "https://arxiv.org/abs/1234.5678"  # send an article or paper by URL
kainote-daemon reader run --dry-run                    # see what the reader would pick, without sending
kainote-daemon reader status                           # last runs, next runs, errors
kainote-daemon search <doc-id> "checkpoint barrier"    # full-text search in one document
```

(`kainote-daemon` is `./target/release/kainote-daemon` in this folder.)

**No tablet?** Try it all on your Mac: run `cargo run -p kainote-daemon -- serve --seed-demo` in one terminal and `cargo run -p kainote-device` (or `-- --device pw3 --scale 1` for the Kindle Paperwhite 3 layout) in another. A window simulates the tablet.

## Configure

Everything lives in `~/.kainote/config.toml`, which is created on first run (mode 0600). Edits apply on the next reader run, with no restart.

```toml
reply = "claude"                 # which bot answers margin questions ("" = queue them for your own agent)

[bots.claude]                    # define bots once, use them by name
kind = "cli"                     # cli · anthropic · xai · openai (any OpenAI-compatible API)
command = ["claude", "-p", "--tools", "", "--no-session-persistence"]
timeout = "180s"

[reader]
writer = "claude"
every = "6h"                     # how often to look for new things
quiet_hours = "23:00-06:30"
rewrite_over_pages = 5           # shorter articles arrive word for word
interests = ["Database internals", "AI agents", "Distributed systems"]

[[reader.sources]]
type = "rss"                     # also: arxiv · search · x_bookmarks · x_timeline
name = "Marc Brooker"
url = "https://brooker.co.za/blog/rss.xml"
```

- **X bookmarks and timeline** are optional and need your own X developer app (the X API is paid per use). Set `x_client_id` under `[reader]`, then run `kainote-daemon x login` once. You use them under your own X developer account, so [X's Developer Agreement and Policy](https://docs.x.com/developer-terms/agreement) apply to you. Among other things, they limit passing posts to third parties (your AI bot sees the posts it triages) and ask you to delete content that was deleted on X. If that doesn't suit you, the `search` source covers public posts without an X app.
- **Prompts** have good defaults. To change one, copy it from [`crates/kainote-daemon/prompts/`](crates/kainote-daemon/prompts) into the folder named by `prompts_dir`.
- **Extensions** add tiles to the APPS tab. See [docs/extensions.md](docs/extensions.md), and [kainote-extensions](https://github.com/geeknarrator/kainote-extensions) for Tic-Tac-Toe.

## For your agents

- [docs/agent-api.md](docs/agent-api.md): push documents, answer margin questions, read exported reviews.
- [skills/remarkable/SKILL.md](skills/remarkable/SKILL.md): a ready-made Claude Code skill. Copy it to `~/.claude/skills/remarkable/` and say *"send this to my reMarkable"*.
- [docs/kainote-markdown.md](docs/kainote-markdown.md): the Markdown that looks best on e-ink.

## Known limitations

- **reMarkable 1 and jailbroken Kindle Paperwhite 3 only.** `./deploy/deploy.sh` is for reMarkable 1 and refuses other models; Kindle PW3 uses its own USB launcher ([deploy/kindle/README.md](deploy/kindle/README.md)). reMarkable 2 and Paper Pro are not supported yet.
- **Tested on firmware 3.29.1.** A reMarkable OS update replaces the system partition and brings the stock software back. Kainote's files survive in `/home/root`, and `reinstall-kainote.sh` puts it back in seconds.
- **It replaces the stock app while it runs.** Stock notebooks, reMarkable cloud sync and handwriting conversion are not available until you switch back (Left + Right).
- **Your computer must be on for new content and AI.** Reading and writing work offline. To avoid that, run the daemon on an always-on Raspberry Pi or VPS ([docs/self-hosting.md](docs/self-hosting.md)). Ink is saved on the tablet and sent when the computer is back.
- **The host runs macOS or Linux.** `install-service` sets up a LaunchAgent on macOS and a systemd user service on Linux. The Linux setup is newer and less tested than the Mac one. Windows is untested.
- **Wi-Fi traffic is not encrypted.** Every request is signed, so others can't forge or change it, but someone on the same network can read your documents. Use USB or a trusted network, or put HTTPS in front (`KAINOTE_CLOUD_URL`, or a VPS behind Caddy as in [docs/self-hosting.md](docs/self-hosting.md)).
- **The Mac's Wi-Fi address is saved at deploy time.** If it changes, run the deploy again, or use USB.
- **AI sees what you ask about.** A margin question sends the paragraph and a picture of your handwriting to the bot you configured.
- **X sources cost money** and need your own X developer app. Other sources are free.
- **It may affect your warranty.** reMarkable's warranty doesn't cover faults caused by developer mode or by software it didn't provide or approve. Kainote comes with no warranty of its own (see [LICENSE](LICENSE)).

## Develop

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --target armv7-unknown-linux-musleabihf -p kainote-device --no-default-features --features rm1
```

| Crate | What it is |
|---|---|
| `kainote-protocol` | Types shared by tablet and daemon, request signing |
| `kainote-hal` | Shared Linux EPDC/evdev drivers for rM1 & Kindle PW3, plus a desktop simulator |
| `kainote-device` | The tablet app |
| `kainote-daemon` | The computer side: HTTP server, reader, layout, AI bots, extensions |

Design notes: [docs/design/reader-and-extensions.md](docs/design/reader-and-extensions.md). Security: [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE). Not affiliated with reMarkable AS or Amazon.
