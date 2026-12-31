# laradar-watcher

A small program that runs beside a monitored Laravel app. It takes the files that
the package `laradarapp/laradar-beacon` writes to a local directory, the *spool*, and sends them to your Laradar server.
What the server has not confirmed stays on disk and is sent again, through outages, restarts and a replaced token.

It is one file without dependencies, for Linux (x86_64 and arm64) and macOS (arm64, version 11 or later).

**Most apps need nothing from this page but [what its messages mean](#what-its-messages-mean).** `php artisan laradar:watch`, a command of
laradar-beacon, downloads this program and runs it with the settings of the app. The README of laradar-beacon explains that. The rest of this
page is for running it as a service of its own, with a user of its own or without PHP.

> **Not released yet.** The Linux binaries, the container image and the system service were built and tried in containers
> on a Mac: arm64 natively, x86_64 only emulated.

- [Before you install it](#before-you-install-it)
- [Linux, as a system service](#linux-as-a-system-service)
- [In a container](#in-a-container)
- [macOS](#macos)
- [Checking the setup](#checking-the-setup)
- [What its messages mean](#what-its-messages-mean)
- [Limits](#limits)
- [Releasing](#releasing)

## Where to download it

<!-- ADDRESS-TO-FILL-IN: both values, and the same image in the Compose example under "In a container". -->

The commands below use these two values. **Neither address exists yet.**

```bash
DOWNLOADS=ADDRESS-TO-FILL-IN     # holds the binaries of version 0.1.0 and SHA256SUMS
IMAGE=laradar-watcher:0.1.0      # the name of an image that you built yourself
```

## Before you install it

1. Install `laradar-beacon` in the app, and set `LARADAR_ENABLED=true` there.
2. Create an environment in Laradar. Its page shows the token.
3. Open a page of the app once. The app creates the spool with its first request. The watcher never creates it, and
   waits until it is there.

The watcher has three settings, all required, and reads them from environment variables only. It does not read the
app's `.env`.

| Variable | Value |
| --- | --- |
| `LARADAR_URL` | The address of your Laradar server, such as `https://laradar.example.com` |
| `LARADAR_TOKEN` | The token of the environment |
| `LARADAR_SPOOL` | The app's directory `storage/laradar`, as an absolute path |

**Run one watcher for each environment, and never two on one spool.** A second one refuses to start. If several servers
run the same app, each has a spool and a watcher of its own, with the same token.

### The shared group

The web server, the queue workers and the watcher often run as different users. All of them must be able to write to
the spool, through **one group that they share**. This is the likeliest thing to go wrong.

On Debian and Ubuntu the web server's group is `www-data`. If your queue workers and scheduled tasks run as another
user, here `deploy`, add that user to the group and restart its processes:

```bash
sudo usermod --append --groups www-data deploy
```

**If you are logged in as that user yourself, log out and in again.** Until then your commands, such as `php artisan`,
do not have the new group.

Then give the spool that group:

```bash
cd /srv/shop                                    # your app
sudo mkdir -p storage/laradar
sudo chgrp -R www-data storage/laradar
sudo find storage/laradar -type d -exec chmod 2775 {} +
```

The `2` in `2775` makes new files and directories take the group of the directory. The group must also be able to
enter every directory above the spool.

## Linux, as a system service

Download the binary for your processor, `x86_64` or `arm64`, and compare its checksum:

```bash
ARCH=x86_64
curl --fail --location --remote-name "$DOWNLOADS/laradar-watcher-linux-$ARCH"
curl --fail --location --remote-name "$DOWNLOADS/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS
sudo install -m 0755 "laradar-watcher-linux-$ARCH" /usr/local/bin/laradar-watcher
```

Create a user for it, and a file for the three settings that only root can read:

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin laradar-watcher
sudo install -m 0600 /dev/null /etc/laradar-watcher.env
sudoedit /etc/laradar-watcher.env
```

```ini
LARADAR_URL=https://laradar.example.com
LARADAR_TOKEN=the-token-of-the-environment
LARADAR_SPOOL=/srv/shop/storage/laradar
```

Check the setup as the user and group that the service will have:

```bash
sudo systemd-run --pipe --wait --uid=laradar-watcher --gid=www-data \
    --property=EnvironmentFile=/etc/laradar-watcher.env /usr/local/bin/laradar-watcher check
```

Then install [`laradar-watcher.service`](laradar-watcher.service) from this repository. If your shared group is not
`www-data`, change `Group=` in it first.

```bash
sudo install -m 0644 laradar-watcher.service /etc/systemd/system/laradar-watcher.service
sudo systemctl daemon-reload
sudo systemctl enable --now laradar-watcher
```

It now starts with the machine, and again five seconds after it ended for any reason. Its messages are in the journal:

```bash
systemctl status laradar-watcher
journalctl --unit laradar-watcher
```

After changing the settings, or replacing the binary by a newer one, run `sudo systemctl restart laradar-watcher`.

## In a container

If the app runs in containers, the app, its queue workers and the watcher must share **a volume that outlives them**,
mounted at the app's `storage/laradar`. Without it, everything not yet sent is lost with the container.

The image holds only the program and its licence. There is no shell in it. By default it runs as the user and group
65532, which cannot write to your app's spool: **set both to those that the app runs as.** Once the app has answered a
request, this shows them, here as `33:33`:

```bash
docker compose exec app stat -c %u:%g storage/laradar/ready
```

Do not take them from `id`. In many images, such as those of PHP with Apache or FPM, it says `0`, although the
requests are handled by another user.

An example for an app whose user and group are 33, as `www-data` is on Debian:

```yaml
services:
  app:
    # as before, and:
    volumes:
      - laradar-spool:/var/www/html/storage/laradar

  queue:
    # as before, and:
    volumes:
      - laradar-spool:/var/www/html/storage/laradar

  watcher:
    image: laradar-watcher:0.1.0        # the same as IMAGE above
    user: "33:33"
    env_file: watcher.env
    environment:
      LARADAR_SPOOL: /spool
    volumes:
      - laradar-spool:/spool
    depends_on:
      - app
    restart: unless-stopped

volumes:
  laradar-spool:
```

- A new volume takes the owner of the directory that it covers in the app's image. Create that directory there with the
  app's user as owner, for example with `RUN install -d -o www-data -g www-data -m 2775 storage/laradar`. `depends_on`
  lets the app's container be the first to use the volume.
- `watcher.env` holds `LARADAR_URL` and `LARADAR_TOKEN`, without quotes. Let only yourself read it: `chmod 600 watcher.env`.
- Run one watcher container for each spool. Do not scale it.

Check the setup, once the app has answered a request:

```bash
docker compose run --rm watcher check
```

The same image without Compose:

```bash
docker run --detach --name laradar-watcher --restart unless-stopped --user 33:33 --env-file watcher.env \
    --env LARADAR_SPOOL=/spool --volume laradar-spool:/spool "$IMAGE"
```

## macOS

For an app on your own Mac with an Apple processor. In a directory of your choice:

```bash
curl --fail --location --remote-name "$DOWNLOADS/laradar-watcher-macos-arm64"
curl --fail --location --remote-name "$DOWNLOADS/SHA256SUMS"
shasum -a 256 --check --ignore-missing SHA256SUMS
mv laradar-watcher-macos-arm64 laradar-watcher
chmod +x laradar-watcher
```

The file is not signed by a developer known to Apple. macOS may therefore refuse to open it if you downloaded it with a
browser. Compare its checksum as above, and then remove the mark that the browser left:

```bash
xattr -d com.apple.quarantine laradar-watcher
```

A file downloaded with `curl` has no such mark, and the command then says `No such xattr`.

Set the three variables, check the setup, and start it:

```bash
export LARADAR_URL=http://127.0.0.1:8000
export LARADAR_SPOOL="$HOME/Code/shop/storage/laradar"
read -rs LARADAR_TOKEN && export LARADAR_TOKEN      # paste the token, which is not shown, and press Enter
./laradar-watcher check
./laradar-watcher
```

It runs until you press Ctrl+C. While all is well, it prints nothing.

## Checking the setup

`laradar-watcher check` tests the spool and the server, changes nothing, and may run beside a working watcher. Run it as
the same user as the watcher. It prints one line for each test, beginning with `ok:` or `failed:`, and ends with
status 0 only if every one is `ok`.

| `failed:` | What to do |
| --- | --- |
| `… does not exist; the app has not written to the spool yet` | Open a page of the app. If that changes nothing, `LARADAR_SPOOL` names another directory than the app uses, or recording is off in the app: it needs `LARADAR_ENABLED=true` or a `LARADAR_TOKEN`, or its configuration is cached: run `php artisan optimize` |
| `cannot create …: Permission denied`, or `cannot` with `read`, `list`, `delete` or `open` | The user of the watcher may not do that in the spool. See [the shared group](#the-shared-group) |
| `the server was reached, but answered …` | See [the answers of the server](#the-answers-of-the-server) |
| `cannot reach the server: …` | The address, name resolution, a firewall or the certificate. The rest of the line says which |
| `LARADAR_URL or LARADAR_TOKEN is malformed: …` | One of them contains a character that it cannot have, such as a space |

`LARADAR_URL is not set`, or the same with another variable, means that it is missing or empty. The program then tests
nothing.

## What its messages mean

It writes to standard error, and only when something is wrong. It never writes the token. **Whatever it reports, it
deletes nothing that the server has not confirmed.**

| Message | Meaning |
| --- | --- |
| `waiting for …, which the app creates with its first request` | There is no spool yet. It goes on by itself once there is one |
| `batch … kept: …` | This batch was not confirmed, for the reason that follows. It is tried again after 10 seconds at most, then less and less often, up to every five minutes. A batch is reported once a minute at most |
| `cannot reach the server: …` | The server is down, or the network or certificate is at fault |
| `the connection broke during the upload: …` | The server or a proxy may have refused the batch before reading it. Run `check`, which shows whether the token is wrong. Otherwise see `413` below |
| `cannot … …: …`, such as `cannot delete /srv/shop/storage/laradar/ready/…: Permission denied` | A file of the spool could not be used. See [the shared group](#the-shared-group) |
| `… problems, the first: …` | Several files of the spool could not be used. Only the first is named |
| `another laradar-watcher already uses …` | It ends, because the spool has a watcher already |
| `the lock of … was lost` | Somebody deleted or replaced `watcher.lock` or the spool while it ran. It takes the lock again, or ends if another watcher has it |
| `usage: laradar-watcher [check]` | It was started with another argument than `check` |

### The answers of the server

| Status | What the watcher says | What to do |
| --- | --- | --- |
| `3xx` | `LARADAR_URL redirects; use the final address` | Often `http://` instead of `https://` |
| `400` | `The ingest headers did not arrive intact; a proxy may have changed them` | Look at the proxy in front of Laradar |
| `401` | `LARADAR_TOKEN is wrong, or was replaced in Laradar` | Set the present token and restart. The backlog is then delivered |
| `404`, `405` | `LARADAR_URL is wrong, or the versions do not match: the server does not know this protocol` | Correct the address, or upgrade Laradar |
| `413` | `The batch is over the size limit of Laradar or of a proxy in front of it, which must allow 9 MB` | Raise the limit of the proxy to at least 9 MiB (9,437,184 bytes) |
| `422` | `The upload was damaged on the way` | If it stays, look at the proxy in front of Laradar |
| `500` | `Laradar failed; see its log` | |
| `503` | `Laradar cannot accept batches for now: its database is down or its disk is nearly full` | It goes on by itself once Laradar does |

Any other status is reported without an explanation, such as `502` from a proxy whose Laradar is down.

## Limits

- **Never delete `watcher.lock`,** nor anything else in the spool. The lock keeps a second watcher away, and the other
  files may be the only copy of your events. An empty `watcher.lock` while no watcher runs is normal.
- Files that wait in the spool count against the limits of `laradar-beacon`. When one is reached, the app records
  nothing more until the watcher has delivered. Its README names them.
- The spool belongs on a healthy local disk, not on a network disk.
- **No outgoing proxy.** The watcher connects to the server directly, and ignores variables such as `HTTPS_PROXY`.
- **Public certificates only.** It trusts Mozilla's list of authorities, which is inside the program, and not those of the
  operating system. A certificate that you or a local tool signed is refused. Plain `http://` works, but then
  the token and your events cross the network unprotected.
- **A line of at least 16 KiB a second (131 kbit/s) delivers any batch.** For that, a large batch gets up to about ten minutes. A
  server that accepts one and never answers holds the watcher for that long, and a power cut in that time can lose what the app
  recorded meanwhile.
- Stopping it takes up to five seconds, in which it tries to deliver what is left. The rest is sent after the next
  start.

## Releasing

Versions are independent of those of Laradar and `laradar-beacon`. The version is in `Cargo.toml`.

1. Run the checks:

   ```bash
   cargo fmt --check
   cargo clippy --all-targets --locked -- -D warnings
   cargo test --locked
   ```

2. Run `bash tests/EndToEnd/run.sh` in the repository of the server, with exactly the commits of the server, the beacon
   and the watcher that belong together. It must end with `PASSED`.
3. Build the binaries. The first command needs a Mac with an Apple processor. `cargo metadata --format-version 1
   --no-deps` shows the `target_directory` that it writes to.

   ```bash
   RUSTFLAGS="--remap-path-prefix=$HOME=/home --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo" \
       cargo build --release --locked --target aarch64-apple-darwin
   docker build --platform linux/amd64 --target binary --output target/linux-x86_64 .
   docker build --platform linux/arm64 --target binary --output target/linux-arm64 .
   ```

   Docker emulates the processor that the machine does not have, which takes several minutes. If that build ends with
   `exec format error`, this Docker cannot. A builder of its own brings an emulator along:

   ```bash
   docker buildx create --name laradar-release --driver docker-container
   docker buildx build --builder laradar-release --platform linux/amd64 --target binary --output target/linux-x86_64 .
   docker buildx rm laradar-release
   ```

   Without `RUSTFLAGS`, the macOS binary would contain the path of your home directory, and with it your user name. In
   the directory of the binary, this must print `0`:

   ```bash
   strings -a laradar-watcher | grep -cF "$HOME"
   ```

4. Name them `laradar-watcher-macos-arm64`, `laradar-watcher-linux-x86_64` and `laradar-watcher-linux-arm64`, put them in
   one directory, and make the checksums there: `shasum -a 256 laradar-watcher-* >SHA256SUMS`.
5. Run `check` with each of them on a machine with that processor. An emulated one proves nothing.
6. Build the image: `docker build --tag laradar-watcher:0.1.0 .`

What follows, from the tag to the upload, is written down once it is decided where releases are published.

## Licence

MIT. See [`LICENSE`](LICENSE).
