# Agent API: send documents and answer margin questions

> Copy and share this file (or paste it into an agent's instructions, `CLAUDE.md`, rules, or scheduled automation) so any independent AI agent can **send plans, briefings, articles, and papers** to your reMarkable 1 AND **reply inline right below your handwritten margin notes** — with **zero API keys** needed inside Kainote.

---

## Overview

The curl examples below read the token like this:

```bash
TOKEN=$(sed -nE 's/^auth_token *= *"([^"]+)".*/\1/p' ~/.kainote/config.toml)
```


I run **Kainote** (`http://127.0.0.1:8787`, data directory `~/.kainote/`) as a live e-ink reading and thinking surface on my reMarkable 1.
- The reMarkable **auto-refreshes its Inbox every 8 seconds**, so anything you push appears automatically.
- Whenever I handwrite a question or comment in the right margin while reading and tap `ASK AI`, Kainote saves a cropped high-contrast PNG (**my handwriting in vivid red ink** over the paragraph context) to the **Agent Question Queue**, and **polls every ~0.6–4 seconds** to render your reply directly beneath my handwriting on the page.

---

## Part 1: Sending Plans, Briefings & Reading Items to My Device

Choose whichever method is easiest for you:

### Option A — HTTP API (`POST /docs`)
```bash
curl -sS -X POST http://127.0.0.1:8787/docs \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "title": "Cache Redesign Plan",
    "category": "plan",
    "source": "AGENT",
    "kind": "markdown",
    "author": "Coding Agent",
    "content": "# Cache Redesign Plan\n\n## Goals\n\n- ...\n"
  }'
```
- `category`: `"plan"` | `"reading"` | `"sketch"`
- `source` (optional): short badge shown on the Inbox row (e.g. `"AGENT"`, `"X BRIEF"`, `"ARXIV"`, `"DOE"`). Defaults to the category badge when omitted.
- `kind`: `"markdown"` | `"plain_text"` | `"sketch"`
- Returns `{ "id": "<doc-id>", "page_count": N, "summary": { ... } }`.

*(Every HTTP request except `GET /health` must be authenticated. Prefer Option B (`kainote-daemon push`), which signs requests automatically. For curl, add `-H "Authorization: Bearer <auth_token>"` with the `auth_token` from `~/.kainote/config.toml`.)*

### Option B — CLI (`kainote-daemon push`) — Files, Stdin, or Web/arXiv URLs
```bash
# Push a Markdown plan
kainote-daemon push plan.md --title "Cache Redesign" --category plan

# Push a reading note or brief from stdin
cat brief.md | kainote-daemon push - --title "Morning Brief" --category reading

# Push any blog post, technical article, or arXiv paper URL
kainote-daemon push "https://arxiv.org/abs/2401.12345" --category reading
```

---

## Part 2: Receiving My Handwritten Margin Questions & Posting Real-Time Inline Replies

When `reply = ""` is set in `~/.kainote/config.toml` and I ask a margin question on my reMarkable, Kainote queues a `PendingQuestion` with:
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
   Blocks until I ask a note on the reMarkable, then outputs the full JSON object including `crop_image_path`.
2. **List pending questions (non-blocking):**
   ```bash
   kainote-daemon questions --json
   # or HTTP:
   curl -sS -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8787/questions/pending
   # Crop image via HTTP:
   # GET http://127.0.0.1:8787/questions/<qid>/crop.png
   ```
3. **Direct filesystem watch:**
   `~/.kainote/questions/pending/<qid>.json` + `<qid>.png`.

### How to Push Your Inline Reply Back to the Page

1. Inspect `crop_image_path` with your vision capability to read my red-ink handwriting and see what I circled or asked.
2. Write a **short plain-text reply** (ideally 25–60 words, no markdown fences or asterisks) so it fits cleanly inside the comment card on e-ink.
3. Post the reply back — it will appear on my reMarkable screen right away:

```bash
# Via CLI:
kainote-daemon reply <question-id> "RocksDB uses leveled compaction by default to keep space amp ~1.1x while trading higher write amp." --agent "Claude"

# Or via HTTP:
curl -sS -X POST http://127.0.0.1:8787/questions/<question-id>/reply \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "agent": "Claude",
    "reply_text": "RocksDB uses leveled compaction by default to keep space amp ~1.1x while trading higher write amp."
  }'
```

---

## Part 3: Pulling Full Exported Notes (`EXPORT` button)

If I finish reading a plan or document and tap **EXPORT** on the reMarkable, all my handwritten notes, stamps, crop PNGs, and inline margin conversations are consolidated into `~/.kainote/reviews/<doc-id>/review.md`:

```bash
kainote-daemon pull <doc-id>          # Print review.md immediately
kainote-daemon wait <doc-id>          # Wait until I tap EXPORT, then print review.md
```

---

## Part 4: Searching a Document and the Reading Position

Long documents are fine: the tablet has a contents panel (from `#`, `##` and `###` headings), handwritten search and go-to-page, and each document reopens on the page last read. So a book can go out as one document; give it clear `#` chapter and `##` section headings. Put `<!-- pagebreak -->` on its own line before each chapter so it opens on a fresh page.

```bash
kainote-daemon search <doc-id> "checkpoint barrier"         # pages that mention it, with snippets
kainote-daemon search <doc-id> "runMailboxLoop" --json      # same, as JSON
kainote-daemon list --json                                  # each doc's `last_page` (0-based), if any
```

Over HTTP: `POST /docs/<id>/search` with `{"query": "..."}` returns `{query, total, hits: [{page, section, snippet}]}` (pages are 0-based). Sending `{"strokes": [...]}` instead has the `reply` bot read handwriting first. `POST /docs/<id>/position` with `{"page": N}` sets where the document reopens.

Matches start at a word or a camelCase hump and may end inside a word, so `checkpoint` finds "checkpoints" and `MailboxLoop` finds `runMailboxLoop`. Text drawn inside SVG figures (code panes, diagram labels) is searched too.

---

## Formatting Tips for E-Ink
- Follow [docs/kainote-markdown.md](docs/kainote-markdown.md) when formatting reading items or summaries.
- Keep paragraphs short (6 sentences or fewer), use `#` / `##` / `###` headings, and put verbatim passages or open design questions in `> blockquotes`.
- Keep GFM tables to 5 columns or fewer with concise cells.
