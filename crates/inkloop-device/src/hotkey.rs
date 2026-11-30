//! Ultra-low-power hardware button chord listener for reMarkable 1.
//! Blocks on `/dev/input/event*` (`gpio-keys`) with ~0% CPU usage and never grabs the device,
//! so normal button presses continue working natively in both stock `xochitl` and `Inkloop`.
//!
//! Holding `Left + Right` physical buttons together for >= 350ms toggles cleanly between
//! stock reMarkable OS (`xochitl.service`) and Inkloop (`inkloop.service`) without rebooting.

#[cfg(target_os = "linux")]
pub fn run_hotkey_daemon() -> anyhow::Result<()> {
    use std::fs::{File, OpenOptions};
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    const EV_KEY: u16 = 0x01;
    const KEY_LEFT: u16 = 105;
    const KEY_RIGHT: u16 = 106;
    const HOLD_DURATION: Duration = Duration::from_millis(350);
    const COOLDOWN: Duration = Duration::from_millis(2000);

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct KernelInputEvent {
        #[cfg(target_pointer_width = "32")]
        tv_sec: u32,
        #[cfg(target_pointer_width = "32")]
        tv_usec: u32,
        #[cfg(target_pointer_width = "64")]
        tv_sec: u64,
        #[cfg(target_pointer_width = "64")]
        tv_usec: u64,
        type_: u16,
        code: u16,
        value: i32,
    }

    fn find_buttons_device() -> Option<(String, File)> {
        for idx in 0..8 {
            let name_path = format!("/sys/class/input/event{idx}/device/name");
            let dev_path = format!("/dev/input/event{idx}");
            let Ok(name) = std::fs::read_to_string(&name_path) else {
                continue;
            };
            let lower = name.trim().to_ascii_lowercase();
            if lower.contains("gpio") || lower.contains("keys") {
                if let Ok(file) = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(Path::new(&dev_path))
                {
                    return Some((dev_path, file));
                }
            }
        }
        None
    }

    fn is_active(unit: &str) -> bool {
        Command::new("systemctl")
            .args(["is-active", "--quiet", unit])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn toggle_os() {
        if is_active("xochitl.service") {
            eprintln!("[hotkey] Left+Right held: switching RM OS -> Inkloop");
            let _ = Command::new("systemctl")
                .args(["stop", "xochitl.service"])
                .status();
            let _ = Command::new("systemctl")
                .args(["start", "--no-block", "inkloop.service"])
                .status();
        } else if is_active("inkloop.service") {
            eprintln!("[hotkey] Left+Right held: switching Inkloop -> RM OS");
            let _ = Command::new("systemctl")
                .args(["stop", "inkloop.service"])
                .status();
            let _ = Command::new("systemctl")
                .args(["start", "--no-block", "xochitl.service"])
                .status();
        } else if !is_active("inkloop-launcher.service") {
            eprintln!("[hotkey] Left+Right held: opening Boot Selector");
            let _ = Command::new("systemctl")
                .args(["start", "--no-block", "inkloop-launcher.service"])
                .status();
        }
    }

    let (dev_path, mut file) = loop {
        if let Some(found) = find_buttons_device() {
            break found;
        }
        thread::sleep(Duration::from_millis(500));
    };
    eprintln!("[hotkey] watching {dev_path} for Left+Right chord (350ms)");

    let mut left_down = false;
    let mut right_down = false;
    let mut chord_since: Option<Instant> = None;
    let mut chord_fired = false;
    let mut last_switch = Instant::now() - COOLDOWN;

    let ev_size = std::mem::size_of::<KernelInputEvent>();
    let mut buf = [0u8; 64 * 24];

    loop {
        // Use poll() so we sleep at literally 0% CPU until a button event occurs,
        // or wake up after 100ms only while a chord is actively being held.
        let timeout_ms = if chord_since.is_some() && !chord_fired {
            50
        } else {
            -1
        };
        let mut pfd = libc::pollfd {
            fd: std::os::unix::io::AsRawFd::as_raw_fd(&file),
            events: libc::POLLIN,
            revents: 0,
        };
        let _ = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };

        if (pfd.revents & libc::POLLIN) != 0 {
            loop {
                match file.read(&mut buf) {
                    Ok(n) if n >= ev_size => {
                        let count = n / ev_size;
                        for i in 0..count {
                            let mut ev = KernelInputEvent::default();
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    buf.as_ptr().add(i * ev_size),
                                    (&mut ev as *mut KernelInputEvent) as *mut u8,
                                    ev_size,
                                );
                            }
                            if ev.type_ == EV_KEY {
                                match ev.code {
                                    KEY_LEFT => left_down = ev.value != 0,
                                    KEY_RIGHT => right_down = ev.value != 0,
                                    _ => {}
                                }
                            }
                        }
                    }
                    _ => break,
                }
            }
        }

        if left_down && right_down {
            if chord_since.is_none() {
                chord_since = Some(Instant::now());
            }
            if !chord_fired
                && last_switch.elapsed() >= COOLDOWN
                && chord_since.is_some_and(|t| t.elapsed() >= HOLD_DURATION)
            {
                chord_fired = true;
                last_switch = Instant::now();
                toggle_os();
            }
        } else {
            chord_since = None;
            chord_fired = false;
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn run_hotkey_daemon() -> anyhow::Result<()> {
    anyhow::bail!("--hotkey-daemon is only supported on Linux (reMarkable 1 hardware)");
}
