# node-terminal

The backend of web-terminal (the browser terminal, a separate repository): run it on each machine you want
shells on. Every browser tab gets its own PTY with a real login shell (or an
`ssh` command), streamed over an encrypted WebSocket. The browser doesn't ssh
anywhere; `ssh`, `vim`, `top` and everything else run here.

```
 browser                                  this machine
┌───────────────────────────┐  wss://     ┌──────────────────────────────┐
│ web-terminal              │ ──────────▶ │ node-terminal                │
│ draws the screen, sends   │  keys       │  one PTY + login shell per   │
│ keystrokes                │ ◀────────── │  tab; any number of browsers │
└───────────────────────────┘  output     └──────────────────────────────┘
```

## Get it

* **Releases**: static Linux binaries (amd64, arm64, armv7, armv6, 386, riscv64),
  no dependencies:

  ```sh
  curl -Lo node-terminal https://github.com/<owner>/node-terminal/releases/latest/download/node-terminal-linux-amd64
  chmod +x node-terminal
  ```

* **Image** (Ubuntu 24.04, amd64 + arm64); shells run inside the container,
  which makes it a handy ssh jump box:

  ```sh
  docker run -d --name node-terminal -p 127.0.0.1:7022:7022 \
    -v node-terminal:/home/terminal/.config/node-terminal ghcr.io/<owner>/node-terminal
  docker logs node-terminal     # token and certificate fingerprint
  ```

  With podman, add `--sysctl net.ipv4.ping_group_range="0 2147483647"` so `ping`
  works in the shells (podman gives containers no raw sockets; `compose.yaml`
  sets it already).

* **Build it**: `docker build -t node-terminal .` (the image), or
  `docker build --target artifacts --output out .` (the static binary and a zip),
  or with Rust installed `./build.sh [--static] [--zip]`.

## Run

```sh
./node-terminal --listen 0.0.0.0:7022
```

Run it as the user whose shells you want to hand out, never as root. The first
start makes an access token (`~/.config/node-terminal/node-token`) and a TLS
certificate next to it, and prints both the token and the certificate's
SHA-256 fingerprint. Without `--listen` it only listens on `127.0.0.1`.

In web-terminal: **Add Server**, address `thishost:7022`, the token.

| Option | |
| --- | --- |
| `--listen ADDR` | default `127.0.0.1:7022` |
| `--name NAME` | name shown in the frontend |
| `--token T` / `NODE_TERMINAL_TOKEN` | a token of your own instead of the generated one |
| `--tls-name NAME` | another host name or IP for the certificate (DNS name, NAT address) |
| `--tls-cert PEM --tls-key PEM` | your own certificate |
| `--allow-origin URL` | only accept the frontend served from URL |
| `--no-tls` | plain `ws://`; everything in clear text, warns loudly |

`--help` lists them all.

### TLS

* The certificate is self-signed, made for this machine's hostname, `localhost`
  and all its IP addresses. It is kept when addresses change later (a new one
  would have to be accepted again in every browser); only a `--tls-name` it lacks
  makes a new one. Delete `~/.config/node-terminal/node-cert.pem` to start over.
* Browsers can't ask about an unknown certificate for a WebSocket. Open
  `https://thishost:7022/` once, compare the fingerprint with the printed one, and
  accept it; web-terminal's **Trust Certificate** button does that.
* To skip that step, use a certificate your machines already trust
  (`--tls-cert/--tls-key`: your own CA, e.g. mkcert, or Let's Encrypt via DNS).

### SSH targets

A server entry in web-terminal can carry an `ssh` command line, for example
`-o ServerAliveInterval=15 -L 8080:localhost:80 -J jump.lan me@office2`. The node
runs `ssh` with exactly those arguments (no shell parses them), so `-L` ports open
on the node, `-R` forwards point back at it, and `-o`, `-J`, `-i` work as usual.

### VPNs and other networks

The shells see the network the node sees. A node running as a plain binary on a
machine connected to OpenVPN (or WireGuard, Tailscale...) reaches the VPN like any
terminal there: `ping 10.8.0.1`, or an entry with the SSH field `me@10.8.0.12`.
In a container, traffic leaves through the host's routes, so VPN addresses usually
work too; VPN DNS names may not resolve (use addresses, or `--dns`). To share the
host's network exactly, run it with `--network host` and pass
`--listen 127.0.0.1:7022` (or a LAN address) after the image name, or it listens
on every interface, the VPN's included. For a VPN on another machine, use that
machine as a jump host in the SSH field (`-J me@vpnbox me@10.8.0.12`), or run a
node there too.

### Shell history

web-terminal keeps one shell history for all its tabs and nodes, in the browser,
and sends it when it opens a shell tab. If the shell is bash, the node hands it
over as bash's history (so ↑ and Ctrl+R find it) and sends each command bash
records back to the browser, which passes it on to its other tabs. For that,
bash starts with a small startup file (in a private directory under `/tmp`,
removed when the tab closes) that reads what a login shell reads
(`/etc/profile`, then `~/.bash_profile`, `~/.bash_login` or `~/.profile`) and
then points the history there. Commands run in web-terminal therefore don't go
to `~/.bash_history`, and the shell isn't strictly a login shell (`exit` ends it,
`logout` doesn't). Other shells, and `ssh` tabs, run as before.

### Uploads

Files dropped on a terminal go where that terminal is working: the shell's
current directory, or, with `ssh` in the foreground, the remote shell's current
directory (sent with ZMODEM through the session; the remote needs `lrzsz`).
Any size up to 4 GiB; existing files are never overwritten.

### As a service

```sh
mkdir -p ~/.local/bin ~/.config/systemd/user
cp node-terminal ~/.local/bin/
cp packaging/node-terminal.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now node-terminal
loginctl enable-linger "$USER"        # keep running after logout
journalctl --user -u node-terminal     # token and fingerprint
```

## Security

A node hands out a shell, as the user it runs as, to anyone with the token.
Keep TLS on: without it the token and every keystroke (passwords typed into
`ssh` included) cross the network in clear text. Failed logins are delayed and
logged with the peer address.

## Releases

Change `VERSION` (e.g. `v0.2.0`, or `v0.2.0-r2` to rebuild) and push to `main`.
`.github/workflows/build.yml` then tests, cross-compiles the six binaries with
`cargo zigbuild`, smoke tests the binary and the image (logs in over wss, runs a
command in a real shell, checks a wrong token is refused, and that ping works in
the image), and publishes the
release `v0.2.0` and `ghcr.io/<owner>/node-terminal:v0.2.0` + `:latest`. The
binaries report the version from `VERSION`; nothing else needs editing, and no
secrets are needed. **Run workflow** in the Actions tab does the same by hand,
with a version override and a build-only option.

GitHub makes new packages private; to `docker pull` without logging in, set the
package's visibility to public once (your profile → Packages).

## Layout

* `crates/node`: the server
* `crates/proto`: the messages it exchanges with web-terminal. web-terminal has
  the same crate; keep the two identical (`PROTOCOL_VERSION` makes a mismatch an
  error instead of a mystery)
* `crates/tls`: the self-signed certificate
* `scripts/`: the CI smoke test (`smoke.sh`, `smoke.py`)
