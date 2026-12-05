# Security

## Reporting a problem

Please report vulnerabilities privately with GitHub's **Report a vulnerability** button on this repository's **Security** tab, not in a public issue. Include steps to reproduce if you can. You should get a reply within a week.

## What Kainote protects, and how

| Area | What is in place |
|---|---|
| Daemon API | Every request except `GET /health` needs an HMAC-SHA256 signature over the method, path, body and a timestamp (5-minute window), or a bearer token. Authentication is checked before the request body is read. |
| Secrets | `~/.kainote/config.toml`, the X token file and `/etc/kainote.env` on the tablet are mode 0600. The deploy script sends the token over SSH stdin, never in a command line. API keys can come from environment variables (`api_key = "env:NAME"`). |
| AI bots | Bots that read untrusted text (articles, posts) get no tools. Every call has a timeout and an output limit. |
| Web fetching | One fetch function with limits on size, time and redirects. It refuses private, loopback and link-local addresses after DNS resolution (SSRF protection). |
| SVG and images | Diagrams are rendered with external resources disabled. Downloaded images are capped at 10 MB, like every other fetch. |
| Extensions | They run as separate processes with a cleared environment, a timeout and output caps. They run as your user, so install only extensions you trust. |
| Tablet | SSH key login only. The deploy script checks the device model before changing anything. Kainote never injects input events. |

## Known gaps

- **Wi-Fi traffic is plain HTTP.** Requests can't be forged or changed, but someone on the same network can read documents and replies. Use USB, a trusted network, or your own HTTPS tunnel (`KAINOTE_CLOUD_URL`).
- **No replay nonce.** A captured request could be replayed within the 5-minute window.
- **The daemon listens on all interfaces (`0.0.0.0:8787`)**, so the tablet can reach it over Wi-Fi. Pass `--bind 127.0.0.1:8787` to `install-service` if you only use USB, and keep the macOS firewall on.
