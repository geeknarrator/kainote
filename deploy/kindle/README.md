# Kainote for Kindle Paperwhite 3 (PW3 / 7th Gen)

Standalone setup guide for running Kainote natively on a jailbroken **Kindle Paperwhite 3** (`G090G1`, `1072 × 1448`, 8bpp i.MX6SL EPDC, frontlight, capacitive touch/stylus).

> Looking for reMarkable 1 setup instead? See the [main README](../../README.md#remarkable-1). Do **not** run `./deploy/deploy.sh` on a Kindle — that script is exclusively for reMarkable 1.

## Prerequisites

- A jailbroken **Kindle Paperwhite 3 (7th Gen)** with [WinterBreak](https://kindlemodding.org/) + `sh_integration` (so `.sh` files in `/mnt/us/documents/` run as root when tapped in the Kindle Library).
- A **Mac** (or Linux host) on the same Wi-Fi network as the Kindle, with:
  - [Rust](https://rustup.rs) and the ARMv7 musl target:
    ```bash
    rustup target add armv7-unknown-linux-musleabihf
    ```
  - `clang`, which the Kindle build uses to compile its C dependencies. On a Mac it comes with the Xcode command line tools (`xcode-select --install`); on Linux, install your distribution's `clang` package.
  - for AI answers, the [`claude` CLI](https://docs.claude.com/en/docs/claude-code/setup), logged in, or an API key for another provider (see [Configure](../../README.md#configure)).
- Optional: a capacitive stylus for handwriting in **DRAW** mode (a finger also works).

Get the code and run every command below from the repository folder:

```bash
git clone https://github.com/geeknarrator/kainote.git
cd kainote
```

## 1. Build and start the daemon on your computer

On your Mac or Linux host, build and install `kainote-daemon` as a background service:

```bash
cargo build --release -p kainote-daemon
./target/release/kainote-daemon install-service
```

- When macOS asks whether `kainote-daemon` may accept incoming network connections, click **Allow**.
- Note two values for step 3:
  - your computer's LAN IP address: `ipconfig getifaddr en0` on macOS, `hostname -I` on Linux;
  - the daemon's token, which it creates on first start. The Kindle can't connect without it:
    ```bash
    grep auth_token ~/.kainote/config.toml
    ```

## 2. Build the Kindle device binary

Cross-compile the static ARMv7 musl binary (no glibc dependency on the Kindle's `3.0.35-lab126` kernel). The `rm1` feature is the Linux e-ink driver shared by the reMarkable 1 and the Kindle, so it is the right one here:

```bash
cargo build --release --target armv7-unknown-linux-musleabihf -p kainote-device --no-default-features --features rm1
```

## 3. Copy files to the Kindle over USB

1. Unlock your Kindle on its normal home screen and plug it into your computer via USB until it enters **USB Drive Mode** (mounts as `/Volumes/Kindle` on macOS, which maps to `/mnt/us` on the Kindle).
2. Copy the binary and launcher script:

   ```bash
   mkdir -p /Volumes/Kindle/kainote
   cp target/armv7-unknown-linux-musleabihf/release/kainote-device /Volumes/Kindle/kainote/kainote-device
   cp deploy/kindle/kainote-pw3.sh /Volumes/Kindle/documents/Kainote.sh
   ```

3. Create `/Volumes/Kindle/kainote/device.env` with your daemon URL and token from step 1:

   ```sh
   KAINOTE_SERVER="http://<your-computer-lan-ip>:8787"
   KAINOTE_TOKEN="<auth_token from ~/.kainote/config.toml>"
   KAINOTE_DEVICE="pw3"
   KAINOTE_CACHE_DIR="/mnt/us/kainote/cache"
   ```

   Only leave out `KAINOTE_TOKEN` if you removed `auth_token` from the daemon's config.

4. Safely eject the Kindle (`sync && diskutil eject /Volumes/Kindle` on macOS) and unplug the USB cable.

## 4. Launch and use Kainote

Open your Kindle Library and tap **Kainote.sh**.

The launcher pauses Kindle's stock UI (`cvm`, `mesquite`, `pillowd`, `awesome`, `Xorg`) while keeping Wi-Fi (`wifid`) active, and resumes everything cleanly when you exit. Your Kindle books and stock software are untouched.

| Control | What it does |
|---|---|
| **READ / DRAW** (top bar or left rail) | Toggle between single-finger reading gestures (edge taps & horizontal swipes turn pages) and fast capacitive stylus drawing (`A2` live ink + velocity smoothing) |
| Two-finger pinch / drag | Zoom and pan pages or Sketchpad in either Read or Draw mode |
| **Sun** icon (Inbox header or left rail) | Cycle the built-in frontlight (`0% / 15% / 35% / 60% / 85%`) |
| **APPS** tab | Opens Sketchpad and installed extensions (legacy `1404 × 1872` extensions are automatically scaled to `1072 × 1448` with inverse-mapped touch ink) |
| **EXIT >** (Inbox header) | Exit Kainote and resume the stock Kindle Library immediately |

## 5. Overlay: write on your Kindle books (experimental)

The overlay lets you write over pages in the **stock Kindle reader**, including books bought from Amazon. The reader keeps running as normal, and Kainote waits in the background. Once installed, it starts with the Kindle, and the full Kainote app opens from its toolbar, so no Kainote scripts stay in your Library.

**Setup:** after steps 1–3 above, copy the overlay installer to the Kindle. It uses the same `kainote-device` binary and `device.env`:

```bash
cp deploy/kindle/kainote-overlay.sh /Volumes/Kindle/documents/KainoteOverlay.sh
```

Eject the Kindle and tap **Kainote Overlay** in the Library once. That:
- starts the overlay, and shows "Kainote is ready" at the bottom of the screen;
- sets it to start whenever the Kindle starts, by adding a small startup job to the Kindle's system (`/etc/upstart/kainote-overlay.conf`);
- takes **Kainote Overlay** and **Kainote.sh** out of the Library (they move to `/mnt/us/kainote/`). The Library may show them until it next refreshes its list.

If the installer can't add the startup job, the overlay still runs until you restart the Kindle, the scripts stay in the Library, and `overlay.log` says why.

**Using it:**

| Action | What happens |
|---|---|
| **Two-finger tap** on a book page (both fingers down briefly, without moving them) | The reader pauses and a toolbar appears at the top: pen, highlighter, eraser, undo, clear page, Ask (✦), **Kainote**, close (X). Write with a finger or a capacitive stylus. |
| **Close (X)**, the power button, or 3 minutes without touching | Your ink is saved and the reader comes back. The ink stays on screen. |
| Turning to a page you wrote on | The ink is drawn back over the page, about half a second after the page appears. |
| **Ask** (✦) | Sends the page and the handwriting you added since the last answer to the Kainote daemon. The daemon passes it to your reply bot (`reply` in `~/.kainote/config.toml`). The answer appears as a card below your note and is saved with the page. |
| **×** on an answer card (while the toolbar is open) | Removes the card. Undo brings it back. The eraser removes cards too. While you're only reading, cards show without the ×, because taps there go to the reader; two-finger tap first. |
| **Kainote** | Saves your ink and opens the full Kainote app (inbox, articles, apps). **EXIT >** in the app brings you back to your book. |

**How pages are recognised:** the Kindle reader does not tell other programs which page is showing. Kainote recognises a page by its pixels instead: it takes a fingerprint of the text area and leaves out the header and footer.

**Limits:**
- Changing the font, font size, margins, line spacing or orientation changes every page's fingerprint. Ink written before the change stops showing up. Change the settings back and the ink comes back.
- Kindle's own highlights, menus and popups change the screen. Ink may disappear while they show, and it comes back after your next touch.
- Portrait only.
- Kainote cannot read the book's text directly. Ask works from an image of the page, so answers depend on the AI reading the page correctly.

**Ask needs the daemon:** the Kindle must reach the daemon at `KAINOTE_SERVER` in `device.env`. The daemon must be a build that has the `POST /overlay/ask` endpoint. You can keep writing while the answer is on its way. Tapping close while waiting asks once more before leaving without the answer.

**Where ink is stored:** each annotated page is a folder in `/mnt/us/kainote/overlay/pages/<id>/`. It holds the page fingerprint (`page.sig`), the strokes and Ask answers in Kainote's usual formats (`ink.json`), and a clean image of the page (`page.png`). Over USB this is `/Volumes/Kindle/kainote/overlay/`. Delete a folder to remove that page's ink.

**Settings** (in `device.env`): `KAINOTE_OVERLAY_FINGERS` sets the number of fingers for the tap (default 2; the Paperwhite 3 touchscreen reports at most two). `KAINOTE_OVERLAY_DIR` moves the ink store.

**Switch it off for a while:** over USB, create an empty file named `overlay.off` in the `kainote` folder (`touch /Volumes/Kindle/kainote/overlay.off`), eject, and restart the Kindle (**Settings → Device Options → Restart**). Delete the file and restart to switch it back on.

**Remove it:** copy the remover to the Library, eject, and tap **Remove Kainote Overlay**:

```bash
cp deploy/kindle/kainote-overlay-remove.sh /Volumes/Kindle/documents/RemoveKainoteOverlay.sh
```

It stops the overlay, deletes the startup job, puts **Kainote.sh** and **Kainote Overlay** back in the Library, and then removes itself. Your ink stays in `/mnt/us/kainote/overlay/`.

**Log:** `/mnt/us/kainote/overlay.log`. After installing, check it for:
- `installed /etc/upstart/kainote-overlay.conf`: the overlay will start with the Kindle.
- `Kainote overlay start (boot)`: it started with the Kindle (about 15 seconds after the Library appears).
- `listening to touch …`: Kainote found the touchscreen.
- `opening the writing toolbar`: your tap was recognised.
- `page … on screen: drew N strokes`: Kainote recognised a page you wrote on.

**Preview on a Mac:** try the toolbar over any page image. Ink is saved in `~/.kainote/overlay-preview`, and running the command again on the same image brings it back:

```bash
cargo run -p kainote-device -- --overlay-preview page.png --scale 1
```

## Troubleshooting

- **Kindle doesn't mount over USB while Kainote is open**: Tap **EXIT >** in Kainote first so the stock Kindle UI resumes and can enter USB Drive Mode, then replug USB if needed.
- **Check logs**: Runtime stdout/stderr is written to `/mnt/us/kainote/kainote.log` (visible at `/Volumes/Kindle/kainote/kainote.log` over USB).
- **Can't reach the computer (`OFF` in header)**: Verify `kainote-daemon` is running, macOS firewall allows incoming connections for `kainote-daemon`, the Kindle is on Wi-Fi (not in Airplane Mode), and `KAINOTE_SERVER` in `device.env` matches your computer's current LAN IP.
- **HTTP 401 errors in `kainote.log`**: `KAINOTE_TOKEN` in `device.env` is missing or doesn't match `auth_token` in `~/.kainote/config.toml` on your computer. Copy it again, without extra spaces.
- **Updating Kainote**: Rebuild `kainote-device`, tap **EXIT >** on the Kindle, plug in USB, replace `/Volumes/Kindle/kainote/kainote-device`, and eject. With the overlay installed, also copy `deploy/kindle/kainote-overlay.sh` to `/Volumes/Kindle/kainote/kainote-overlay.sh` if it changed, then restart the Kindle: the overlay runs a copy made when it started.
- **Overlay: the reader stops responding after a two-finger tap**: the writing toolbar may not have appeared. Press the power button, or wait 3 minutes, and the reader resumes. As a last resort, hold the power button for about 20 seconds to restart the Kindle. If it keeps happening, switch the overlay off with `overlay.off` (above) and check `overlay.log`.
- **Overlay: the two-finger tap does nothing**: `overlay.log` has a `touch ended` line for every touch, with the number of fingers seen. Keep both fingers still and lift them within about a second.

## Mac Simulator Testing

Preview the `1072 × 1448` PW3 layout and capacitive Read/Draw toggle on macOS (`D` toggles Read/Draw):

```bash
cargo run -p kainote-device -- --device pw3 --scale 1
```
