# AGENTS.md

Instructions for AI coding agents working in this repository. Humans: see [README.md](README.md).

Kainote replaces the stock app on a **reMarkable 1** with a fast reading and note-taking app. A daemon on the user's computer does the fetching, layout and AI work.

## If the user asks you to set up Kainote

**Daemon on a Raspberry Pi, a VPS or another Linux machine?** If the user mentions one, or says their computer won't always be on, follow [docs/self-hosting.md](docs/self-hosting.md) instead of the steps below. It uses the same rules and reuses steps 2 and 3 for the tablet.

Otherwise, follow these steps in order. Run each check, and don't skip ahead when one fails. Tell the user in one line what each step does before you run it.

### Rules

- **Never type, store or ask the user to paste the tablet's root password.** The user types it themselves, once, in their own terminal (step 3).
- **Never write input events to the tablet** (`/dev/input/*`, `evtest`, fake `BTN_TOOL_*`). On the rM1 an injected eraser event draws real lines on the user's page.
- **Never pass `KAINOTE_ALLOW_ANY_MODEL=1`.** On anything other than a reMarkable 1, Kainote would take over a screen it can't drive.
- **Get a clear yes before step 5.** Deploying replaces the stock app on the tablet until the user switches back.
- **Don't run `kainote-daemon x login` or add API keys** unless the user asks. Both involve the user's accounts and money.

### Steps

1. **Check the computer.** These steps assume a Mac. On Linux they work too (the deploy installs a systemd user service), but read [docs/self-hosting.md](docs/self-hosting.md) first for build tools and `loginctl enable-linger`.

   ```bash
   cargo --version && rustup --version && clang --version | head -1
   rustup target add armv7-unknown-linux-musleabihf
   ```

   If Rust is missing, ask the user to install it from https://rustup.rs. Don't pipe an installer to a shell without asking. If clang is missing on macOS, the user runs `xcode-select --install`.

2. **Connect the tablet.** Ask the user to plug the tablet in by USB and unlock it. Then check:

   ```bash
   ping -c 1 -t 3 10.11.99.1
   ```

   Over Wi-Fi, ask the user for the tablet's IP address instead, and use it wherever these steps say `10.11.99.1`. The address is shown under GPLv3 Compliance on the screen in step 3.

3. **SSH key login.** Test it:

   ```bash
   ssh -o BatchMode=yes -o ConnectTimeout=6 root@10.11.99.1 true
   ```

   If that fails:
   1. If `~/.ssh/id_ed25519.pub` doesn't exist, run `ssh-keygen -t ed25519 -N "" -f ~/.ssh/id_ed25519`, with the user's agreement.
   2. Ask the user to open **Settings → Help → Copyrights and licenses** on the tablet (or **General → Help → About → Copyrights and licenses**) and find the password under **GPLv3 Compliance**.
   3. Ask the user to run `ssh-copy-id root@10.11.99.1` **in their own terminal** and type that password.
   4. Run the test again.

4. **Preflight.** This changes nothing:

   ```bash
   ./deploy/deploy.sh --check            # or: ./deploy/deploy.sh --check <tablet-ip>
   ```

   Every line must be `ok` or `warn`. Fix each `FAIL` using the hint it prints, then run it again.
   - `warn claude CLI not found` means margin AI and the reader won't work until a bot is set up. Tell the user, and offer to help them configure one later in `~/.kainote/config.toml`.

5. **Deploy, after the user says yes.**

   ```bash
   ./deploy/deploy.sh                    # or: ./deploy/deploy.sh <tablet-ip>
   ```

   - It takes a few minutes the first time, because it compiles.
   - macOS may show a dialog asking to allow incoming connections for `kainote-daemon`. Tell the user to click **Allow**.
   - The tablet switches to Kainote at the end.

6. **Verify.**

   ```bash
   ssh root@10.11.99.1 systemctl is-active kainote.service     # expect: active
   ./target/release/kainote-daemon list                         # the daemon answers
   ./target/release/kainote-daemon push README.md --category plan --title "Hello from Kainote"
   ```

   Ask the user to confirm that "Hello from Kainote" appears in the **PLANS** tab within about 10 seconds.

7. **Tell the user how to undo:**
   - Hold **Left + Right** on the tablet to switch to the stock app.
   - Run `./deploy/rollback.sh` to go back to stock for good.
   - After a reMarkable OS update, run `ssh root@10.11.99.1 /home/root/reinstall-kainote.sh` to put Kainote back.

### Troubleshooting

| Symptom | Cause and fix |
|---|---|
| `ssh: connect … timed out` on 10.11.99.1 | The USB cable is charge-only, or the tablet is locked or asleep. Try another cable and unlock the tablet. |
| `Permission denied (publickey…)` | The key isn't installed yet. Repeat step 3. |
| `model '…' is not a reMarkable 1` | Stop. Kainote supports only the reMarkable 1. |
| Tablet shows Kainote but says it can't reach the computer | The daemon isn't running (macOS: `launchctl kickstart -k gui/$(id -u)/com.kainote.daemon`; Linux: `systemctl --user restart kainote-daemon`), the macOS firewall blocked it, or the computer's Wi-Fi IP changed (run the deploy again, or use USB). |
| Margin answers say no bot is configured | Install and log in to the `claude` CLI, or add another bot under `[bots.*]` in `~/.kainote/config.toml`. |
| After a reMarkable OS update the stock app is back | `ssh root@10.11.99.1 /home/root/reinstall-kainote.sh` |

## If the user asks you to change the code

- Build and test before you commit:

  ```bash
  cargo fmt --check
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  cargo build --release --target armv7-unknown-linux-musleabihf -p kainote-device --no-default-features --features rm1
  ```

- Tests never use the network or a real AI CLI. Use the fixtures in `crates/kainote-daemon/tests/fixtures/`, the `mock` bot and local `TcpListener`s.
- The daemon fetches the web only through `net::fetch`, runs processes only through `proc::run`, and calls models only through `bots::complete`. Keep it that way.
- Keep it small. No new dependency without a clear reason, no traits with a single implementation, no frameworks of your own.
- Test UI changes on the desktop simulator (`cargo run -p kainote-device`) or the headless backend, never by injecting input on a real tablet.
- Design background: [docs/design/reader-and-extensions.md](docs/design/reader-and-extensions.md).

## If the user wants to send things to their tablet

Use `kainote-daemon push` as described in [docs/agent-api.md](docs/agent-api.md), formatted per [docs/kainote-markdown.md](docs/kainote-markdown.md). A Claude Code skill for this is in [skills/remarkable/SKILL.md](skills/remarkable/SKILL.md).
