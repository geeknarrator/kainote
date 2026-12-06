use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};

const LABEL: &str = "com.kainote.daemon";
const SYSTEMD_UNIT: &str = "kainote-daemon.service";
const ENV_FILE: &str = "daemon.env";
/// Secrets copied from the installing shell into the service's environment.
const PASSTHROUGH_VARS: [&str; 4] = [
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "XAI_API_KEY",
    "KAINOTE_TOKEN",
];

/// Keeps `kainote-daemon serve` running in the background: a LaunchAgent on macOS,
/// a systemd user service on Linux.
pub fn install_service(bind: &str, data_dir: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        install_launchd_service(bind, data_dir)
    } else if cfg!(target_os = "linux") {
        install_systemd_service(bind, data_dir)
    } else {
        bail!("install-service supports macOS and Linux; run `kainote-daemon serve` yourself here")
    }
}

pub fn uninstall_service() -> Result<()> {
    if cfg!(target_os = "macos") {
        uninstall_launchd_service()
    } else if cfg!(target_os = "linux") {
        uninstall_systemd_service()
    } else {
        bail!("install-service supports macOS and Linux only")
    }
}

fn systemd_user_dir() -> Result<PathBuf> {
    let base = match std::env::var("XDG_CONFIG_HOME") {
        Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var("HOME").context("HOME not set")?).join(".config"),
    };
    Ok(base.join("systemd/user"))
}

fn systemctl_user(args: &[&str]) -> Result<crate::proc::ProcOutput> {
    let mut full = vec!["--user"];
    full.extend_from_slice(args);
    let spec = crate::proc::ProcSpec {
        program: "systemctl",
        args: &full,
        cwd: None,
        clear_env: false,
        env: &[],
    };
    crate::proc::run(&spec, &[], Duration::from_secs(30), 64 * 1024)
        .context("failed to run systemctl --user")
}

fn install_systemd_service(bind: &str, data_dir: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("could not determine kainote-daemon binary path")?;
    let home = std::env::var("HOME").context("HOME not set")?;
    let unit_dir = systemd_user_dir()?;
    fs::create_dir_all(&unit_dir)?;
    fs::create_dir_all(data_dir)?;

    let env_path = data_dir.join(ENV_FILE);
    let passthrough: Vec<(&str, String)> = PASSTHROUGH_VARS
        .iter()
        .filter_map(|v| {
            let val = std::env::var(v).ok()?;
            (!val.trim().is_empty()).then(|| (*v, val.trim().to_string()))
        })
        .collect();
    if write_env_file_if_missing(&env_path, &passthrough)? {
        println!("Wrote {} (mode 0600)", env_path.display());
    } else {
        println!(
            "Kept existing {} (edit it to change API keys or TZ)",
            env_path.display()
        );
    }

    let unit_path = unit_dir.join(SYSTEMD_UNIT);
    fs::write(
        &unit_path,
        systemd_unit(&exe, data_dir, bind, Path::new(&home), &env_path),
    )
    .with_context(|| format!("failed to write {}", unit_path.display()))?;

    let ok = |args: &[&str]| systemctl_user(args).map(|o| o.success).unwrap_or(false);
    let started =
        ok(&["daemon-reload"]) && ok(&["enable", SYSTEMD_UNIT]) && ok(&["restart", SYSTEMD_UNIT]);
    if started {
        println!(
            "Installed & started systemd user service: {}",
            unit_path.display()
        );
        println!("Daemon is now running in the background at http://{bind}");
        println!("Logs: journalctl --user -u kainote-daemon -f");
    } else {
        println!("Wrote systemd unit to {}", unit_path.display());
        println!("Start it with: systemctl --user daemon-reload && systemctl --user enable --now {SYSTEMD_UNIT}");
    }

    let user = std::env::var("USER").unwrap_or_default();
    let linger = crate::proc::run(
        &crate::proc::ProcSpec {
            program: "loginctl",
            args: &["show-user", &user, "--property=Linger", "--value"],
            cwd: None,
            clear_env: false,
            env: &[],
        },
        &[],
        Duration::from_secs(10),
        4 * 1024,
    );
    let lingering = linger
        .map(|out| String::from_utf8_lossy(&out.stdout).trim() == "yes")
        .unwrap_or(false);
    if !lingering {
        println!(
            "To keep the daemon running after you log out, and start it at boot, run once:\n  sudo loginctl enable-linger {user}"
        );
    }
    Ok(())
}

fn uninstall_systemd_service() -> Result<()> {
    let unit_path = systemd_user_dir()?.join(SYSTEMD_UNIT);
    if unit_path.exists() {
        // The service may already be stopped; remove the unit regardless.
        let _ = systemctl_user(&["disable", "--now", SYSTEMD_UNIT]);
        fs::remove_file(&unit_path)?;
        let _ = systemctl_user(&["daemon-reload"]);
        println!(
            "Stopped and removed systemd user service: {}",
            unit_path.display()
        );
    } else {
        println!("systemd user service is not installed.");
    }
    Ok(())
}

/// Creates the service's environment file (mode 0600) unless it already exists.
/// Returns whether a new file was written.
fn write_env_file_if_missing(path: &Path, vars: &[(&str, String)]) -> Result<bool> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("failed to create {}", path.display())),
    };
    let mut body = String::from(
        "# Environment for kainote-daemon under systemd. Keep this file mode 0600.\n\
         # After editing: systemctl --user restart kainote-daemon\n\
         #\n\
         # API key for an `anthropic` bot (api_key = \"env:ANTHROPIC_API_KEY\" in config.toml):\n\
         # ANTHROPIC_API_KEY=\n\
         # Time zone for quiet_hours and reader schedules (servers often default to UTC):\n\
         # TZ=Europe/Berlin\n",
    );
    for (name, val) in vars {
        body.push_str(&format!("{name}={val}\n"));
    }
    file.write_all(body.as_bytes())?;
    Ok(true)
}

/// Escapes a value for a double-quoted systemd unit setting (`%` specifiers, quotes, backslashes).
fn systemd_quote(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

fn systemd_unit(exe: &Path, data_dir: &Path, bind: &str, home: &Path, env_file: &Path) -> String {
    let home = home.display().to_string();
    // ~/.local/bin is where the `claude` CLI installs on Linux.
    let path = format!("{home}/.local/bin:{home}/.cargo/bin:/usr/local/bin:/usr/bin:/bin");
    format!(
        "[Unit]\n\
         Description=Kainote daemon (reMarkable 1 companion)\n\
         \n\
         [Service]\n\
         ExecStart={exe} --data-dir {data} serve --bind {bind}\n\
         Environment={path}\n\
         EnvironmentFile=-{env}\n\
         Restart=always\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe = systemd_quote(&exe.display().to_string()),
        data = systemd_quote(&data_dir.display().to_string()),
        bind = systemd_quote(bind),
        path = systemd_quote(&format!("PATH={path}")),
        env = env_file.display().to_string().replace('%', "%%"),
    )
}

/// Installs a macOS LaunchAgent so `kainote-daemon serve` stays running automatically at login.
fn install_launchd_service(bind: &str, data_dir: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("could not determine kainote-daemon binary path")?;
    let home = std::env::var("HOME").context("HOME not set")?;
    let agents_dir = PathBuf::from(&home).join("Library/LaunchAgents");
    let logs_dir = PathBuf::from(&home).join("Library/Logs");
    fs::create_dir_all(&agents_dir)?;
    fs::create_dir_all(&logs_dir)?;

    let plist_path = agents_dir.join(format!("{LABEL}.plist"));
    let stdout_log = logs_dir.join("kainote-daemon.log");
    let stderr_log = logs_dir.join("kainote-daemon.err.log");

    // Ensure Homebrew / usr/local / cargo bins are in PATH under launchd so local CLI agents (`claude`, `gemini`, `codex`) work seamlessly.
    let mut env_xml = format!(
        "        <key>PATH</key>\n        <string>{}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>\n        <key>HOME</key>\n        <string>{}</string>\n",
        xml_escape(&home),
        xml_escape(&home),
    );
    for var in PASSTHROUGH_VARS {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                env_xml.push_str(&format!(
                    "        <key>{var}</key>\n        <string>{}</string>\n",
                    xml_escape(&val)
                ));
            }
        }
    }

    let env_section = if env_xml.is_empty() {
        String::new()
    } else {
        format!("    <key>EnvironmentVariables</key>\n    <dict>\n{env_xml}    </dict>\n")
    };

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--data-dir</string>
        <string>{data_dir}</string>
        <string>serve</string>
        <string>--bind</string>
        <string>{bind}</string>
    </array>
{env_section}    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{stdout_log}</string>
    <key>StandardErrorPath</key>
    <string>{stderr_log}</string>
</dict>
</plist>
"#,
        exe = xml_escape(&exe.display().to_string()),
        data_dir = xml_escape(&data_dir.display().to_string()),
        bind = xml_escape(bind),
        stdout_log = xml_escape(&stdout_log.display().to_string()),
        stderr_log = xml_escape(&stderr_log.display().to_string()),
    );

    fs::write(&plist_path, plist)
        .with_context(|| format!("failed to write {}", plist_path.display()))?;

    let plist_str = plist_path.display().to_string();
    let unload_spec = crate::proc::ProcSpec {
        program: "launchctl",
        args: &["unload", &plist_str],
        cwd: None,
        clear_env: false,
        env: &[],
    };
    // Service may not be loaded yet on a fresh install; ignore unload result.
    let _ = crate::proc::run(&unload_spec, &[], Duration::from_secs(15), 64 * 1024);

    let load_spec = crate::proc::ProcSpec {
        program: "launchctl",
        args: &["load", "-w", &plist_str],
        cwd: None,
        clear_env: false,
        env: &[],
    };
    let load_out = crate::proc::run(&load_spec, &[], Duration::from_secs(15), 64 * 1024)
        .context("failed to run launchctl load")?;

    if load_out.success {
        println!(
            "Installed & started macOS LaunchAgent: {}",
            plist_path.display()
        );
        println!("Daemon is now running in the background at http://{bind}");
        println!("Logs: {}", stdout_log.display());
    } else {
        println!("Wrote LaunchAgent plist to {}", plist_path.display());
        println!(
            "Run manually to start: launchctl load -w {}",
            plist_path.display()
        );
    }
    Ok(())
}

fn uninstall_launchd_service() -> Result<()> {
    let home = std::env::var("HOME").context("HOME not set")?;
    let plist_path = PathBuf::from(&home)
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"));
    if plist_path.exists() {
        let plist_str = plist_path.display().to_string();
        let unload_spec = crate::proc::ProcSpec {
            program: "launchctl",
            args: &["unload", "-w", &plist_str],
            cwd: None,
            clear_env: false,
            env: &[],
        };
        // Service may already be unloaded; remove plist file regardless.
        let _ = crate::proc::run(&unload_spec, &[], Duration::from_secs(15), 64 * 1024);
        fs::remove_file(&plist_path)?;
        println!("Stopped and removed LaunchAgent: {}", plist_path.display());
    } else {
        println!("LaunchAgent is not installed.");
    }
    Ok(())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_unit_quotes_paths_and_escapes_specifiers() {
        let unit = systemd_unit(
            Path::new("/home/pi/my kainote/kainote-daemon"),
            Path::new("/home/pi/.kainote%x"),
            "127.0.0.1:8787",
            Path::new("/home/pi"),
            Path::new("/home/pi/.kainote/daemon.env"),
        );
        assert!(unit.contains(
            "ExecStart=\"/home/pi/my kainote/kainote-daemon\" --data-dir \"/home/pi/.kainote%%x\" serve --bind \"127.0.0.1:8787\"\n"
        ));
        assert!(unit.contains("Environment=\"PATH=/home/pi/.local/bin:/home/pi/.cargo/bin:"));
        assert!(unit.contains("EnvironmentFile=-/home/pi/.kainote/daemon.env\n"));
        assert!(unit.contains("Restart=always"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn env_file_is_private_and_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("kainote-env-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(ENV_FILE);
        let _ = fs::remove_file(&path);

        let vars = [("ANTHROPIC_API_KEY", "sk-test".to_string())];
        assert!(write_env_file_if_missing(&path, &vars).unwrap());
        let body = fs::read_to_string(&path).unwrap();
        assert!(body.contains("\nANTHROPIC_API_KEY=sk-test\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        assert!(!write_env_file_if_missing(&path, &[]).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
        fs::remove_dir_all(&dir).unwrap();
    }
}
