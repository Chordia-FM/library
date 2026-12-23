# library - Chordia

> The lightweight, self-hosted server you run at home or in the cloud. It scans your music,
> indexes it, and streams it **bit-perfect** directly to authorized clients, so your audio never
> touches the Hub.

[![CI](https://img.shields.io/badge/CI-passing-brightgreen)](#)
[![Release](https://img.shields.io/github/v/release/Chordia-FM/library)](https://github.com/Chordia-FM/library/releases/latest)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-orange)](./LICENSE)

## Overview

A single static binary. It pairs once with your global account, scans the folders you point it
at, indexes metadata + fingerprints into local SQLite, and serves audio over authenticated HTTP
Range. It also relays tracks for DJ rooms and buffers scrobbles when the Hub is unreachable.

Each physical server can host several **logical libraries** (e.g. "Hi-Fi Archive", "Family
Collection") and share each independently. See the
[topology](https://github.com/chordia-fm/contracts/blob/main/docs/ARCHITECTURE.md#1-topology).

## Architecture

- **Stack:** Rust · Axum 0.8 · Tokio · SQLx · SQLite.
- **Responsibilities:** pairing · scan + watch (with full re-index + progress) · metadata +
  fingerprint · catalog API · bit-perfect Range streaming · listener-controlled quality tiers ·
  own-copy match · edition + canonical-artist sync · DJ relay ·
  offline scrobble buffer/forward · directory heartbeat · Discord music bot (one per token,
  Components V2 UI, DAVE voice).
- **Talks to:** the Hub (HTTPS control), clients (HTTPS Range), and peer libraries (relay pulls).
- **Security:** every request carries a Hub-signed capability token, validated **offline** against
  the Hub JWKS. Clients pin the server's TLS fingerprint advertised in the Hub directory.

## Connectivity

The server is **directly reachable**: open/forward `bind_port` on your router. There is no Hub
relay of normal streams. If you can't port-forward, front it with a tunnel (Cloudflare Tunnel /
Tailscale), which is documented but not required.

## Install

You need a [Chordia](https://chordia.dev) account and a 64-bit Intel or AMD machine that can read your
music. The server is set up from the browser: the first time it starts it prints a one-time link.

To listen from another device, or to share with friends, it also needs a public `https://` address:
set it as `hub_endpoint` before you open that link. [`deploy/README.md`](./deploy/README.md) shows two
ways to get one, a Cloudflare Tunnel or your own domain. Without it, only a browser on the same
machine can play your music.

### With Docker

```bash
git clone https://github.com/Chordia-FM/library
cd library/deploy
cp .env.example .env                                         # MUSIC_DIR: your music folder
cp chordia-library.prod.example.toml chordia-library.toml    # hub_endpoint: your https address
```

Edit both files, then start it and look for the link:

```bash
docker compose -f compose.prod.yaml up -d
docker compose -f compose.prod.yaml logs library
```

### On Linux, without Docker

One file that needs nothing else installed, on any distribution. Lower quality tiers and volume
levelling use `ffmpeg` when it is there, and songs without an album are recognised by their sound with
Chromaprint's `fpcalc` (`libchromaprint-tools` on Debian and Ubuntu).

```bash
mkdir -p ~/chordia/data && cd ~/chordia
curl -fLo chordia-library https://github.com/Chordia-FM/library/releases/latest/download/chordia-library-linux-x86_64
chmod +x chordia-library
ln -s /path/to/your/music data/music    # the server only sees folders inside data/music
```

Save this next to it as `chordia-library.toml`:

```toml
bind_port = 8443
data_dir = "./data"
backend_url = "https://api.chordia.dev"
frontend_url = "https://chordia.dev"
# hub_endpoint = "https://music.example.com"

[scan]
dedupe_reuploads = false    # true moves lower-quality copies of a track to data/superseded
```

Start it, open the link it prints, sign in and pick your folders:

```bash
./chordia-library
```

To keep it running after you log out and start it with the machine, stop it with Ctrl+C and make it a
service:

```bash
sudo tee /etc/systemd/system/chordia-library.service >/dev/null <<EOF
[Unit]
Description=Chordia library
Wants=network-online.target
After=network-online.target

[Service]
User=$USER
WorkingDirectory=$HOME/chordia
ExecStart=$HOME/chordia/chordia-library
Restart=on-failure

[Install]
WantedBy=multi-user.target
EOF
sudo systemctl enable --now chordia-library
sudo journalctl -u chordia-library    # the link is here if you have not paired yet
```

### Update

Keep the data folder (Docker: the `library-data` volume): it holds the index and the pairing.

```bash
# Docker, in library/deploy
docker compose -f compose.prod.yaml pull && docker compose -f compose.prod.yaml up -d

# Linux, in ~/chordia
curl -fLo new https://github.com/Chordia-FM/library/releases/latest/download/chordia-library-linux-x86_64
chmod +x new && mv new chordia-library && sudo systemctl restart chordia-library
```

## Configuration

TOML file (path via `CHORDIA_LIBRARY_CONFIG`, default `./chordia-library.toml`). See
[`config/chordia-library.example.toml`](./config/chordia-library.example.toml).

The Discord bot is the `discord` cargo feature (on by default; the desktop app builds without it).
It needs no privileged intents: `GUILDS`, `GUILD_VOICE_STATES` and `GUILD_MESSAGES` (without message
content), the `bot` + `applications.commands` scopes, and the permissions in the dashboard's invite
link — see `src/discord/client.rs` (`INTENTS`) and `identity.rs` (`invite_url`, which asks for no permissions). Its icons
are [Phosphor](https://phosphoricons.com) (MIT, vendored in `assets/phosphor/`), tinted and uploaded
as application emojis on first connection (`src/discord/emoji.rs`).
It links libopus, built from source by `libopus_sys`, so a source build needs **cmake** and a C
compiler. On Windows with a Visual Studio newer than your cmake, set `CMAKE_GENERATOR=Ninja`.

## Development

Building needs [`contracts`](https://github.com/Chordia-FM/contracts) and
[`i18n`](https://github.com/Chordia-FM/i18n) checked out next to this repository.

```bash
rustup update stable          # needs rustc >= 1.85
cp config/chordia-library.example.toml chordia-library.toml   # edit paths
cargo run                     # scans, indexes, serves on bind_port
curl localhost:8443/health    # -> ok
cargo test
cargo clippy -- -D warnings
sqlx migrate run --database-url sqlite://data/library.sqlite
```

## License

AGPL-3.0, see [LICENSE](./LICENSE).
