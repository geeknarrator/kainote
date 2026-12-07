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

## Troubleshooting

- **Kindle doesn't mount over USB while Kainote is open**: Tap **EXIT >** in Kainote first so the stock Kindle UI resumes and can enter USB Drive Mode, then replug USB if needed.
- **Check logs**: Runtime stdout/stderr is written to `/mnt/us/kainote/kainote.log` (visible at `/Volumes/Kindle/kainote/kainote.log` over USB).
- **Can't reach the computer (`OFF` in header)**: Verify `kainote-daemon` is running, macOS firewall allows incoming connections for `kainote-daemon`, the Kindle is on Wi-Fi (not in Airplane Mode), and `KAINOTE_SERVER` in `device.env` matches your computer's current LAN IP.
- **HTTP 401 errors in `kainote.log`**: `KAINOTE_TOKEN` in `device.env` is missing or doesn't match `auth_token` in `~/.kainote/config.toml` on your computer. Copy it again, without extra spaces.
- **Updating Kainote**: Rebuild `kainote-device`, tap **EXIT >** on the Kindle, plug in USB, replace `/Volumes/Kindle/kainote/kainote-device` (and `Kainote.sh` if changed), and eject.

## Mac Simulator Testing

Preview the `1072 × 1448` PW3 layout and capacitive Read/Draw toggle on macOS (`D` toggles Read/Draw):

```bash
cargo run -p kainote-device -- --device pw3 --scale 1
```
