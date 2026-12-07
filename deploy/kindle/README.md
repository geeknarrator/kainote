# Kainote for Kindle Paperwhite 3 (PW3 / 7th Gen)

Standalone setup guide for running Kainote natively on a jailbroken **Kindle Paperwhite 3** (`G090G1`, `1072 × 1448`, 8bpp i.MX6SL EPDC, frontlight, capacitive touch/stylus).

> Looking for reMarkable 1 setup instead? See the [main README](../../README.md#remarkable-1). Do **not** run `./deploy/deploy.sh` on a Kindle — that script is exclusively for reMarkable 1.

## Prerequisites

- A jailbroken **Kindle Paperwhite 3 (7th Gen)** with [WinterBreak](https://kindlemodding.org/) + `sh_integration` (so `.sh` files in `/mnt/us/documents/` run as root when tapped in the Kindle Library).
- A **Mac** (or Linux host) on the same Wi-Fi network with [Rust](https://rustup.rs) and the ARMv7 musl target installed:
  ```bash
  rustup target add armv7-unknown-linux-musleabihf
  ```
- Optional: a capacitive stylus for handwriting in **DRAW** mode (a finger also works).

## 1. Build and start the daemon on your computer

On your Mac or Linux host, build and install `kainote-daemon` as a background service:

```bash
cargo build --release -p kainote-daemon
./target/release/kainote-daemon install-service
```

- When macOS asks whether `kainote-daemon` may accept incoming network connections, click **Allow**.
- Note your computer's LAN IP address (e.g. `ipconfig getifaddr en0` on macOS) and, if authentication is enabled, the `auth_token` in `~/.kainote/config.toml`.

## 2. Build the Kindle device binary

Cross-compile the static ARMv7 musl binary (no glibc dependency on the Kindle's `3.0.35-lab126` kernel):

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

3. Create `/Volumes/Kindle/kainote/device.env` with your daemon URL and optional token:

   ```sh
   KAINOTE_SERVER="http://<your-computer-lan-ip>:8787"
   KAINOTE_DEVICE="pw3"
   KAINOTE_CACHE_DIR="/mnt/us/kainote/cache"
   # Set this if auth_token is configured in ~/.kainote/config.toml:
   # KAINOTE_TOKEN="<your-auth-token>"
   ```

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

## Troubleshooting

- **Kindle doesn't mount over USB while Kainote is open**: Tap **EXIT >** in Kainote first so the stock Kindle UI resumes and can enter USB Drive Mode, then replug USB if needed.
- **Check logs**: Runtime stdout/stderr is written to `/mnt/us/kainote/kainote.log` (visible at `/Volumes/Kindle/kainote/kainote.log` over USB).
- **Can't reach the computer (`OFF` in header)**: Verify `kainote-daemon` is running, macOS firewall allows incoming connections for `kainote-daemon`, and `KAINOTE_SERVER` in `device.env` matches your computer's current LAN IP.
- **Updating Kainote**: Rebuild `kainote-device`, tap **EXIT >** on the Kindle, plug in USB, replace `/Volumes/Kindle/kainote/kainote-device` (and `Kainote.sh` if changed), and eject.

## Mac Simulator Testing

Preview the `1072 × 1448` PW3 layout and capacitive Read/Draw toggle on macOS (`D` toggles Read/Draw):

```bash
cargo run -p kainote-device -- --device pw3 --scale 1
```
