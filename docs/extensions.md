# Kainote Extensions (Protocol v1)

Extensions add interactive pen apps and games as tiles in the **APPS** tab on the tablet without loading third-party code on the device. Each extension is an ordinary executable on your Mac that `kainote-daemon` runs CGI-style once per event: one JSON request on `stdin`, one JSON response on `stdout`, then exit.

## Directory Layout & `extension.toml`

Install an extension by placing a folder under `~/.kainote/extensions/<id>/`:

```text
~/.kainote/extensions/tictactoe/
  extension.toml
  kainote-tictactoe
```

```toml
# extension.toml
id = "tictactoe"                 # must match folder name ([A-Za-z0-9_-], <= 64 chars)
name = "Tic-Tac-Toe"             # label shown on the APPS tile
command = ["./kainote-tictactoe"]
timeout = "3s"                   # optional; default "3s", max "10s"
```

To hide an installed extension without deleting its files, list its ID in `~/.kainote/config.toml`:

```toml
[extensions]
disabled = ["tictactoe"]
```

## Protocol v1

### Request (`stdin`)

```json
{
  "v": 1,
  "event": "open",
  "state": null,
  "page": { "width": 1404, "height": 1872 },
  "ink": [
    { "points": [[410.5, 580.0], [452.0, 622.5]] }
  ]
}
```

- `event`:
  - `"open"` — runs the first time a tile is opened when no saved session exists yet (`state` is `null`, `ink` is `[]`). Once `~/.kainote/apps/<id>.json` exists, re-opening the tile resumes the saved session directly without re-running `"open"`.
  - `"ink"` — runs after pen-quiet (`750 ms`) with the opaque `state` from the previous turn and the user's new stroke points in page pixels (`0..1404` × `0..1872`).
  - `"reset"` — runs when the user taps **New** in the app top bar (`state` is `null`, `ink` is `[]`), replacing the saved session.
- `state`: arbitrary JSON value owned by the extension and persisted by the daemon between turns.

### Response (`stdout`)

```json
{
  "state": { "turn": 1 },
  "clear": false,
  "draw": [
    { "line": [252, 720, 1152, 720] },
    { "circle": [702, 870, 88] },
    { "rect": [1120, 180, 200, 84] },
    { "text": { "x": 1180, "y": 204, "size": 36, "value": "NEW" } },
    { "polyline": [[300, 300], [360, 260], [420, 300]] },
    { "arrow": [300, 400, 500, 400] }
  ],
  "status": "Your move"
}
```

- `clear`: when `false`, the user's strokes stay on the page and `draw` strokes are appended; when `true`, the canvas is cleared and replaced by `draw`.
- `draw`: vector primitives converted by the daemon into strokes the tablet already renders.
- `status`: short plain-text line shown in the app top bar.

## Limits & Failure Handling

- **Timeout:** default `3s`, capped at `10s`. Timed-out extensions have their entire process group killed with `SIGKILL`.
- **Output size:** `stdout` is capped at `1 MiB` (`1,048,576` bytes).
- **Primitive count:** `draw` is capped at `2,000` primitives per response.
- **Coordinate clamping:** all coordinates are clamped to the `1404 × 1872` page.
- **Session safety:** non-zero exit codes, invalid JSON, timeouts, and limit violations never overwrite `~/.kainote/apps/<id>.json`. The last line of `stderr` (or a concise limit error if `stderr` is empty) is shown as `status`.

## Security & Trust Model

The daemon clears the child process environment except `HOME` and `PATH` and sets the working directory to `~/.kainote/extensions/<id>/` so API keys in the daemon environment are not inherited.

Extensions run as your macOS user account, with the same access as any local program you install. Only install extensions you trust; Kainote never downloads or installs extensions automatically.

## 30-Line Python Example

Save as `~/.kainote/extensions/dots/dots.py` (`chmod +x dots.py`) alongside an `extension.toml` with `command = ["./dots.py"]`:

```python
#!/usr/bin/env python3
import json, sys

req = json.load(sys.stdin)
pts = [p for s in req.get("ink", []) for p in s.get("points", [])]
state = req.get("state") or {"count": 0}

if req["event"] in ("open", "reset") or not pts:
    out = {
        "state": {"count": 0},
        "clear": True,
        "draw": [{"text": {"x": 380, "y": 160, "size": 38, "value": "TAP ANYWHERE"}}],
        "status": "Tap or draw anywhere on the page",
    }
else:
    cx = sum(p[0] for p in pts) / len(pts)
    cy = sum(p[1] for p in pts) / len(pts)
    n = state["count"] + 1
    out = {
        "state": {"count": n},
        "clear": False,
        "draw": [
            {"circle": [cx, cy, 48]},
            {"text": {"x": cx - 14, "y": cy - 16, "size": 32, "value": str(n)}},
        ],
        "status": f"Placed #{n} at ({int(cx)}, {int(cy)})",
    }

json.dump(out, sys.stdout)
```

Test any extension directly from a terminal with `stdin`/`stdout`:

```sh
echo '{"v":1,"event":"open","state":null,"page":{"width":1404,"height":1872},"ink":[]}' | ./dots.py
```
