---
name: remarkable
description: Send plans, specs, designs, reports or any Markdown artifact to the user's reMarkable tablet (Kainote), optionally wait for their handwritten review and revise from it. Use when the user says "send this to my remarkable", "put this on my tablet", "/remarkable", "let me review this on the remarkable", or asks for a plan they want to read and mark up on e-ink.
---

# Send to reMarkable (Kainote)

The user reads on a reMarkable 1 running Kainote. A daemon on their computer (`kainote-daemon`, data in `~/.kainote/`) renders Markdown into e-ink pages; the tablet picks new documents up within seconds. The user can highlight, write in the margin, stamp (Question, Key Point, Bookmark, Follow-up), ask an AI in the margin, then tap **EXPORT**.

## 1. Write the artifact as a Markdown file

Write it to a real file (in the repo for plans, e.g. `plans/<slug>.md`, or `/tmp/kainote-<slug>.md` for one-offs). Pushing a file (not stdin) lets the review map each note back to `file:line`.

E-ink rules (the tablet is 1404×1872, monochrome, no scrolling sideways):
- Start with `# Title`. Use `##`/`###` sections, short paragraphs, lists.
- Tables: at most 5 columns, short cells. Code blocks: keep lines under ~70 chars.
- Diagrams: a fenced ```` ```svg ```` block, `viewBox="0 0 900 H"`, black strokes 2–4 px, white or `#eeeeee` fills, text ≥ 22 px, no external references. Or skip diagrams.
- No colour, no images by URL, no raw URLs in prose (put one `Source:` line at the end if needed).
- Full rules: `docs/kainote-markdown.md` in the Kainote repository.

## 2. Push it

```bash
kainote-daemon push <file.md> --category plan --title "<Short title>" --badge CLAUDE
```

- `--category plan` for plans, specs, designs, PR reviews; `--category reading` for reports, explainers, research notes.
- The command prints `-> id: <doc-id>`. Keep that id.
- If `kainote-daemon` is not on PATH, use `target/release/kainote-daemon` inside the Kainote checkout.
- If it fails with a connection error, the daemon is down: tell the user to run `launchctl kickstart -k gui/$(id -u)/com.kainote.daemon`. Do not retry in a loop.

Tell the user the title, page count and that it is in **PLANS** (or **READING**).

## 3. Optional: wait for their review and revise

Only when the user asked for a review loop ("review it on the tablet and I'll mark it up", "wait for my notes"):

```bash
kainote-daemon wait <doc-id> --timeout 3600
```

This blocks until the user taps EXPORT, then prints `review.md`: for each annotated region, the source `file:line` range, the anchored text, stamps, margin AI Q&A, and the path to a crop PNG of their handwriting (red ink). Read every crop PNG to see what they wrote. Then:

1. List each note and what you will change.
2. Edit the original file.
3. Push the revision as a new document with the same title plus ` (v2)`.

A short AI summary of their notes is written a minute later to `~/.kainote/reviews/<doc-id>/learnings.md` and mirrored to `~/Documents/Kainote-Archive/Documents/<date>-<title>/LEARNINGS.md`. Use it as a second view, but the crops and `review.md` are the source of truth.

## Other commands

- `kainote-daemon list` — documents on the tablet with ids and status.
- `kainote-daemon pull <doc-id>` — print the latest `review.md` without waiting.
- `kainote-daemon push "<https url>" --category reading` — fetch a web article or arXiv paper and send it.
