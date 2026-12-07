# Kainote Markdown

Kainote Markdown is the small, documented Markdown subset rendered by the Kainote paginator for 226 DPI monochrome e-ink (`1404x1872`). The reader's condense and brief prompts produce Kainote Markdown directly, and kept short originals are converted into the same subset without altering the author's prose.

## Document Header

Every reading document starts with an H1 title followed immediately by one italic metadata line:

```markdown
# <Title>
*<Source> · <Author> · <Date> · <N> pages*
```

When a longer source article was condensed (`> rewrite_over_pages`), the metadata line states the original length:

```markdown
# <Title>
*<Source> · <Author> · <Date> · condensed from <N> pages*
```

## Key Points (Condensed Articles Only)

Condensed articles include a `## Key points` section right below the header with 3–6 bullets. Every bullet must state a concrete fact — a measured number with its setup/units, a mechanism, a result, or a limitation. Kept originals never add a synthetic `## Key points` section.

## Quotes

Verbatim quotes from the source must be preserved character for character (never paraphrased or edited) and attributed to the speaker or author:

- Block quote form:
  ```markdown
  > Exact passage from the source.
  — Author Name
  ```
- Inline form: `"Exact passage from the source"` with the speaker named in the surrounding sentence.

## Sections, Lists, Code, and Tables

- **Headings:** `##` and `###` sections following the order and logic of the source.
- **Paragraphs:** Plain prose paragraphs. For condensed articles (ASD-STE100), descriptive sentences are at most 25 words, procedural sentences at most 20 words, and paragraphs at most 6 sentences (quotes, code, tables, and math are exempt).
- **Lists:** Bullet (`-`) and numbered (`1.`) lists, including nested lists.
- **Code:** Fenced code blocks (` ```lang ... ``` `).
- **Tables:** GitHub-Flavored Markdown tables with **5 columns or fewer** and short cell text so columns fit the e-ink reading width without horizontal scrolling.
- **Page breaks:** A line holding only `<!-- pagebreak -->` starts a fresh page (never an empty one). Use it between the chapters of a long document.

## Math

Parsed with `pulldown-cmark` `ENABLE_MATH`:

- Inline math: `$...$`
- Display math: `$$...$$` on its own block

Prefer clean TeX with each symbol defined once.

## Figures

Two figure forms are supported:

1. **Source image reference:** `![caption](fig:N)` re-uses extracted source image `N`, converted and dithered for 16-level e-ink. Every `fig:N` must correspond to a valid source image index.
2. **Drawn SVG diagram (condensed articles only, at most 2):** A fenced ```` ```svg ```` block for architecture diagrams, sequence flows, state machines, or simple plots of numbers stated in the source:
   - `viewBox="0 0 900 H"` (fixed width `900`)
   - Monochrome only: black strokes (`2–4 px`), fills restricted to white or light grey, no colour
   - Text size `>= 22 px`
   - Self-contained XML: no external `<image href>`, stylesheets, or network/file references

## Links and Trailing Source Line

- Do not place raw URLs, `"read more"`, or `"click here"` links inside the body text.
- End the document with a single canonical source line:

```markdown
Source: https://example.com/path/to/original
```
