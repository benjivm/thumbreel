# thumbreel

Generates Plex video preview thumbnails on the GPU via VAAPI (Intel, AMD) or CUDA (NVIDIA, experimental).

**Warning**: thumbreel relies on undocumented Plex behaviour (the bundle hash and the preview flag), which a Plex update may break. If Plex stops setting the preview flag, thumbreel writes `<state-dir>/HALTED` and pauses until it's deleted. Parts that fail are listed in `<state-dir>/failed-parts` and skipped until their line is deleted (or the file's size changes).

## Requirements

- Plex Media Server
- Disable video preview thumbnail generation (Settings > Library > Generate video preview thumbnails: never).
- ffmpeg ([jellyfin-ffmpeg](https://github.com/jellyfin/jellyfin-ffmpeg/releases) is recommended so HDR thumbnails look nice)
- A GPU (optional). VAAPI needs a render node and driver. CUDA needs the NVIDIA driver and an ffmpeg built with CUDA (like jellyfin-ffmpeg). CUDA support is currently **experimental**.

## Install

Download from [Releases](../../releases), then:

```sh
sha256sum -c thumbreel-x86_64-linux.sha256
sudo install -m 755 thumbreel-x86_64-linux /usr/local/bin/thumbreel
```

There are lots of ways to setup when thumbreel runs, but here is a systemd example using a timer (as root or as the Plex user; see [File ownership](#a-note-on-file-ownership)).

You can also use the [Docker image](#docker).

A run exits immediately when everything is up to date, which is why the example below uses a 5m timer:

```ini
# /etc/systemd/system/thumbreel.service
[Unit]
Description=thumbreel: generate Plex preview thumbnails
After=network-online.target plexmediaserver.service
Wants=network-online.target

[Service]
Type=oneshot
User=root
StateDirectory=thumbreel
Environment=THUMBREEL_FFMPEG=/usr/lib/jellyfin-ffmpeg/ffmpeg
ExecStart=/usr/local/bin/thumbreel
```

```ini
# /etc/systemd/system/thumbreel.timer
[Unit]
Description=Frequent thumbreel run

[Timer]
OnBootSec=5m
OnUnitInactiveSec=5m

[Install]
WantedBy=timers.target
```

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now thumbreel.timer
```

### From source

Needs [Rust](https://rustup.rs):

```sh
cargo build --release
sudo install -m 755 target/release/thumbreel /usr/local/bin/thumbreel
```

## Options

| Option                | Description                                                                                                                                                                                                                                                                                   | Default                                                                               |
| --------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| `-n`, `--dry-run`     | Displays what would be done, then exits                                                                                                                                                                                                                                                       |                                                                                       |
| `-w`, `--workers N`   | Parallel jobs                                                                                                                                                                                                                                                                                 | `2`                                                                                   |
| `-l`, `--limit N`     | Process at most N parts this run                                                                                                                                                                                                                                                              | unlimited                                                                             |
| `--section KEY`       | Only this library section (repeatable)                                                                                                                                                                                                                                                        | all sections                                                                          |
| `--regenerate RK`     | Redo the previews of this item by ratingKey (repeatable), replacing the existing BIF once the new one is complete. Skips the library scan and ignores `--section`, `--limit` and the failed-parts list. Restart Plex afterwards, because it caches the old index                              |                                                                                       |
| `--ffmpeg PATH`       | ffmpeg binary                                                                                                                                                                                                                                                                                 | `$THUMBREEL_FFMPEG`, else `ffmpeg` on `PATH`                                          |
| `--decode MODE`       | `auto`, `vaapi`, `cuda` (experimental) or `sw`. `auto` uses the first GPU whose startup check passes: CUDA GPU 0 if an NVIDIA driver is loaded (`/dev/nvidiactl`, or WSL2's `/usr/lib/wsl/lib/libcuda.so.1`), then each `/dev/dri/renderD*` with VAAPI; else the CPU                          | `auto`                                                                                |
| `--device DEV`        | A VAAPI render node (`/dev/dri/renderD129`) or a CUDA GPU index (`1`)                                                                                                                                                                                                                         | see `--decode`                                                                        |
| `--plex-data DIR`     | Plex data dir (see [Plex data dir](#plex-data-dir))                                                                                                                                                                                                                                           | `$THUMBREEL_PLEX_DATA`, else found automatically                                      |
| `--url URL`           | Plex server URL, `http://` or `https://` (certificate always verified). Token from `$PLEX_TOKEN`, else `Preferences.xml` in the Plex data dir                                                                                                                                                 | `http://127.0.0.1:32400`                                                              |
| `--path-map FROM=TO`  | Read Plex's `FROM/...` paths at `TO/...` on this host (repeatable; longest match wins)                                                                                                                                                                                                        |                                                                                       |
| `--state-dir DIR`     | State directory                                                                                                                                                                                                                                                                               | `$STATE_DIRECTORY`, else `$XDG_STATE_HOME/thumbreel`, else `~/.local/state/thumbreel` |
| `--analyze-timeout S` | Seconds to wait for the preview flag                                                                                                                                                                                                                                                          | `120`                                                                                 |
| `--audit`             | Read-only: check every existing preview's frame count against the part's duration, list short ones (truncated or damaged), then exit                                                                                                                                                          |                                                                                       |
| `--every SECS`        | Keep running: start a new run SECS seconds after each one ends, until stopped (the Docker image's default, `300`). A failed run is logged and retried; `HALTED` is re-checked every round, so deleting it resumes on the next round. Conflicts with `--dry-run`, `--audit` and `--regenerate` |                                                                                       |
| `--no-color`          | Plain output; also `NO_COLOR=1`. Color is only used when stdout is a terminal                                                                                                                                                                                                                 |                                                                                       |
| `-h`, `--help`        | Show help                                                                                                                                                                                                                                                                                     |                                                                                       |
| `-V`, `--version`     | Show version                                                                                                                                                                                                                                                                                  |                                                                                       |

## Docker

`ghcr.io/benjivm/thumbreel` (amd64 and arm64) holds thumbreel and jellyfin-ffmpeg. On amd64 that brings its own VAAPI
drivers (Intel iHD and i965, AMD radeonsi), so the host needs only the kernel driver and `/dev/dri`. On arm64
jellyfin-ffmpeg has no VAAPI, so decoding runs on the CPU (or CUDA, untested). By default it runs
`--every 300`: a run, then another 5 minutes after it ends, until the container stops.

Mount Plex's config dir (the one holding `Library/`) at `/config`, where thumbreel finds the data dir, and the media
at the same paths Plex sees. The token is read from `Preferences.xml`; set `PLEX_TOKEN` to override it.

```yaml
services:
    thumbreel:
        image: ghcr.io/benjivm/thumbreel
        network_mode: host # reaches Plex at the default http://127.0.0.1:32400
        devices:
            - /dev/dri:/dev/dri
        volumes:
            - /path/to/plex/config:/config
            - /path/to/media:/media:ro
            - ./thumbreel:/state # lock, HALTED, failed-parts
        restart: unless-stopped
```

Without host networking, point `--url` at Plex: `command: ["--every", "300", "--url", "http://plex:32400"]`.
One-off commands work too: `docker compose run --rm thumbreel --dry-run`.

### NVIDIA

Install the [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html)
on the host, then replace `devices:` in the thumbreel service with:

```yaml
runtime: nvidia
environment:
    - NVIDIA_VISIBLE_DEVICES=all
    - NVIDIA_DRIVER_CAPABILITIES=compute,video,utility
```

jellyfin-ffmpeg in the amd64 image already has CUDA, NVDEC and `scale_cuda`. CUDA is experimental.

## Plex data dir

By default, thumbreel uses the first of these that holds a `Preferences.xml`:

| # | Path                                                                             | Setup                                        |
| - | -------------------------------------------------------------------------------- | -------------------------------------------- |
| 1 | `$PLEX_MEDIA_SERVER_APPLICATION_SUPPORT_DIR/Plex Media Server`                   | Plex's own variable, set by its systemd unit |
| 2 | `/var/lib/plexmediaserver/Library/Application Support/Plex Media Server`         | Debian, Ubuntu, Fedora, CentOS               |
| 3 | `/config/Library/Application Support/Plex Media Server`                          | Docker: linuxserver/plex, plexinc/pms-docker |
| 4 | `/var/snap/plexmediaserver/common/Library/Application Support/Plex Media Server` | snap                                         |
| 5 | `/volume1/PlexMediaServer/AppData/Plex Media Server`                             | Synology DSM 7                               |
| 6 | `/volume1/Plex/Library/Application Support/Plex Media Server`                    | Synology DSM 6                               |
| 7 | `/share/CACHEDEV1_DATA/.qpkg/PlexMediaServer/Library/Plex Media Server`          | QNAP                                         |
| 8 | `/usr/local/plexdata/Plex Media Server`                                          | FreeBSD                                      |

Pass `--plex-data` to specify manually.

## Preview interval

thumbreel takes one frame every `GenerateBIFFrameInterval` seconds (Plex's own setting for its previews, default 2;
read from the server, else `Preferences.xml`), so its previews match what Plex would make. Valid values are 1 to 60; others log a warning and fall back to 2.

## A note on file ownership

As root, thumbreel gives the directories and previews it creates to the owner of `Media/localhost` in the Plex data
dir, so Plex can still change or remove them. Any root-owned directory on the path to a preview it writes goes to that
owner too. As Plex's user, everything is already Plex's. As any other user, the previews belong to that user and Plex
can only read them.
