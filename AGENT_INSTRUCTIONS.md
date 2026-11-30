# Instructions for AI Agents — Reading & Live Margin Replies on My reMarkable 1 (`kainote`)

> Copy and share this file (or paste it into an agent's instructions, `CLAUDE.md`, rules, or scheduled automation) so any independent AI agent can **send plans, X briefings, articles, and papers** to your reMarkable 1 AND **reply inline right below your handwritten margin notes** — with **zero API keys** needed inside Kainote.

---

## Overview

I run **Kainote** (`http://127.0.0.1:8787`, data directory `~/.kainote/`) as a live e-ink reading and thinking surface on my reMarkable 1.
- The reMarkable **auto-refreshes its Inbox every 8 seconds**, so anything you push appears automatically.
- Whenever I handwrite a question or comment in the right margin while reading, Kainote saves a cropped high-contrast PNG (**my handwriting in vivid red ink** over the paragraph context) to the **Agent Question Queue**, and **polls every ~1.2 seconds** to render your reply directly beneath my handwriting on the page.

---

## Part 1: Sending Posts, Plans, X Briefings & Articles to My Device

Choose whichever method is easiest for you:

### Option A — Drop a Markdown File into the Watched Inbox (Zero Dependencies)
Simply write a `.md` file into the matching subfolder (auto-ingested within 3 seconds and moved to `processed/`):

- **Plans & design docs** (`PLANS` tab): `~/.kainote/inbox/plans/<name>.md`
- **X / Twitter briefings** (`X FEED` tab): `~/.kainote/inbox/x_feed/<name>.md`
- **CS / DB / AI papers & blogs** (`PAPERS & BLOGS` tab): `~/.kainote/inbox/articles/<name>.md`

The first `# Heading` becomes the document title on the reMarkable.

### Option B — HTTP API (`POST /docs`)
```bash
curl -sS -X POST http://127.0.0.1:8787/docs \
  -H "Content-Type: application/json" \
  -d '{
    "title": "X Briefing — DBs & AI Agents",
    "category": "x_feed",
    "kind": "markdown",
    "author": "Grok Agent",
    "content": "# X Briefing — DBs & AI Agents\n\n## Storage Engines\n\n- ...\n"
  }'
```
- `category`: `"plan"` | `"x_feed"` | `"article"` | `"sketch"`
- `kind`: `"markdown"` | `"plain_text"` | `"sketch"`
- Returns `{ "id": "<doc-id>", "page_count": N, "summary": { ... } }`.

### Option C — CLI (`kainote-daemon push`) — Files, Stdin, or Web/arXiv URLs
```bash
# Push a Markdown plan
kainote-daemon push plan.md --title "Cache Redesign" --category plan

# Push a Grok X digest from stdin
cat x_digest.md | kainote-daemon push - --title "Morning X Feed" --category x-feed

# Push any blog post, technical article, or arXiv paper URL (auto-extracted to clean Markdown)
kainote-daemon push "https://arxiv.org/abs/2401.12345" --category article
```

---

## Part 2: Receiving My Handwritten Margin Questions & Posting Real-Time Inline Replies

When I write something in the margin on my reMarkable and lift the pen (~2s pause), Kainote queues a `PendingQuestion` with:
- `id`: question ID
- `doc_id`, `doc_title`, `page`
- `anchor_text`: the paragraph/section next to my handwriting
- `crop_image_path`: absolute path to a tight RGB PNG showing the paragraph + **my handwritten note in crimson red ink**
- `prior_replies`: previous margin replies on that page (for multi-turn threads)

### How to Receive Questions (Pick Any)

1. **Blocking CLI wait (ideal for a persistent background watcher agent):**
   ```bash
   kainote-daemon next-question --wait --json
   ```
   Blocks until I write a note on the reMarkable, then outputs the full JSON object including `crop_image_path`.
2. **List pending questions (non-blocking):**
   ```bash
   kainote-daemon questions --json
   # or HTTP:
   curl -sS http://127.0.0.1:8787/questions/pending
   # Crop image via HTTP:
   # GET http://127.0.0.1:8787/questions/<qid>/crop.png
   ```
3. **Direct filesystem watch:**
   `~/.kainote/questions/pending/<qid>.json` + `<qid>.png`.

### How to Push Your Inline Reply Back to the Page

1. Inspect `crop_image_path` with your vision capability to read my red-ink handwriting and see what I circled or asked.
2. Write a **crisp, concise plain-text reply** (ideally 25–60 words, no markdown fences or asterisks) so it fits cleanly inside the right margin card on e-ink.
3. Post the reply back — it will appear on my reMarkable screen within ~1 second right underneath my handwriting:

```bash
# Via CLI:
kainote-daemon reply <question-id> "RocksDB uses leveled compaction by default to keep space amp ~1.1x while trading higher write amp." --agent "Claude"

# Or via HTTP:
curl -sS -X POST http://127.0.0.1:8787/questions/<question-id>/reply \
  -H "Content-Type: application/json" \
  -d '{
    "agent": "Claude",
    "reply_text": "RocksDB uses leveled compaction by default to keep space amp ~1.1x while trading higher write amp."
  }'
```

---

## Part 3: Pulling Full Exported Notes (`EXPORT` button)

If I finish reading a plan/document and tap **EXPORT** on the reMarkable, all my handwritten notes, stamps, crop PNGs, and inline margin conversations are consolidated into `~/.kainote/reviews/<doc-id>/review.md`:

```bash
kainote-daemon pull <doc-id>          # Print review.md immediately
kainote-daemon wait <doc-id>          # Wait until I tap EXPORT, then print review.md
```

---

## Formatting Tips for E-Ink
- Keep paragraphs short (3–5 lines), use clear `#` / `##` headings and bullet points, and put open design questions in `> blockquotes`.
- Avoid wide tables; the reading column is ~65–75 characters wide so the right third of the page stays clean for handwriting and inline replies.
- Focus on **plans, design docs, X digests, articles, blogs, and CS/DB/AI papers** (no raw PR git diffs).
