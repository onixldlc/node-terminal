node-terminal - static Linux binary (no dependencies, runs on any distribution
of this architecture).

Run it as the user whose shells you want to hand out (never as root):

    chmod +x node-terminal
    ./node-terminal --listen 0.0.0.0:7022

On first start it prints
  * the access token        (saved in ~/.config/node-terminal/node-token)
  * the TLS fingerprint     (certificate in ~/.config/node-terminal/node-cert.pem)

In the web-terminal frontend: Add Server -> address <this host>:7022 and the token.
The first time, press "Trust Certificate" (or open https://<this host>:7022/),
check that the fingerprint matches, and accept the certificate.

Useful options (./node-terminal --help for all):
  --listen ADDR          default 127.0.0.1:7022 (this machine only)
  --name NAME            name shown in the frontend
  --tls-name NAME        extra host name or IP for the certificate (DNS name,
                         NAT address, ...); hostname and local IPs are automatic
  --tls-cert/--tls-key   use your own certificate instead
  --allow-origin URL     only accept the frontend served from URL
  --no-tls               plain ws://, everything in clear text (don't)

Run it as a service (systemd user unit included):

    mkdir -p ~/.local/bin ~/.config/systemd/user
    cp node-terminal ~/.local/bin/
    cp node-terminal.service ~/.config/systemd/user/
    systemctl --user daemon-reload
    systemctl --user enable --now node-terminal
    loginctl enable-linger "$USER"        # keep running after logout
    journalctl --user -u node-terminal     # token and fingerprint

File uploads into an ssh session need lrzsz on the remote host
(apt install lrzsz / dnf install lrzsz).
