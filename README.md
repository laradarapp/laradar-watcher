# laradar-watcher

A small program that runs beside a monitored Laravel app. It takes the files that
the package `laradarapp/laradar-beacon` writes to a local directory, the *spool*, and sends them to your Laradar server.
What the server has not confirmed stays on disk and is sent again, through outages, restarts and a replaced token.

It is one file without dependencies, for Linux (x86_64 and arm64) and macOS (arm64, version 11 or later).

**Most apps need nothing from this page but [what its messages mean](#what-its-messages-mean).** `php artisan laradar:watch`, a command of
laradar-beacon, downloads this program and runs it with the settings of the app. The README of laradar-beacon explains that. The rest of this
page is for running it as a service of its own, with a user of its own or without PHP.

> **What was tried where.** As a system service it ran on a server with Debian 13 (x86_64), through a restart of the machine and
> outages of Laradar. The container image ran on a Mac (arm64). A Linux server with an arm64 processor has not been tried.

- [Before you install it](#before-you-install-it)
- [Linux, as a system service](#linux-as-a-system-service)
- [In a container](#in-a-container)
- [macOS](#macos)
- [Checking the setup](#checking-the-setup)
- [What its messages mean](#what-its-messages-mean)
- [Limits](#limits)
- [Releasing](#releasing)

## Where to download it

The commands below use these two values:

```bash
DOWNLOADS=https://github.com/laradarapp/laradar-watcher/releases/download/v0.2.1     # the binaries and SHA256SUMS
IMAGE=ghcr.io/laradarapp/laradar-watcher:0.2.1
```

## Before you install it

1. Install `laradar-beacon` in the app, and set `LARADAR_ENABLED=true` there.
2. Create an environment in Laradar. Its page shows the token.
3. Open a page of the app once. The app creates the spool with its first request. The watcher never creates it, and
   waits until it is there.

The watcher has three required settings and two optional ones, and reads them from environment variables only. It does not
read the app's `.env`.

| Variable | Value |
| --- | --- |
| `LARADAR_URL` | The address of your Laradar server, such as `https://laradar.example.com` |
| `LARADAR_TOKEN` | The token of the environment |
| `LARADAR_SPOOL` | The app's directory `storage/laradar`, as an absolute path |
| `LARADAR_PROXY` | Optional. The HTTP proxy through which this machine reaches Laradar: `http://host:port`, or `http://user:password@host:port`. The port is required |
| `LARADAR_CA_FILE` | Optional. A PEM file with the certificate of your own authority, as a full path. Only needed if no public authority signed the certificate of Laradar |

With `LARADAR_PROXY`, everything goes through a tunnel that the proxy opens with `CONNECT`, also to an `http://` address of
Laradar. Special characters in the user name and password are percent-encoded, such as `%40` for `@` and `%2F` for `/`. Other
variables, such as `HTTPS_PROXY` and `NO_PROXY`, are ignored.

The authorities in `LARADAR_CA_FILE` are trusted **in addition to** the public ones. The file may hold several certificates. It
needs the certificate **of the authority**, not that of the server, and the user of the watcher must be able to read it. It is
read once, at the start, so restart the watcher after changing it. A `.crt` or `.cer` file may be in DER form, which
this command turns into PEM:

```bash
openssl x509 -inform der -in authority.cer -out authority.pem
```

Set it only where it is needed. A server with a public certificate is still accepted, but it then sees a broken
connection before each request, because the watcher tries the authorities of the file first.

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
sudo find storage/laradar -type d -exec chmod 2770 {} +
```

The `2` in `2770` makes new files and directories take the group of the directory. The `0` at its end keeps all other
users of the machine out. The group must also be able to enter every directory above the spool.

**A spool that was made by version 0.2.1 or older** lets other users see what is in it. From the next version on, the watcher takes
that from `storage/laradar`, `tmp`, `ready`, `batches` and `watcher.lock` when it starts, where they belong to its own user. It may
not change what belongs to another user, such as the web server. Then run the last two of the commands above once, and this one:

```bash
sudo chmod 660 storage/laradar/watcher.lock
```

Every process that uses the spool has to be in the group by then. If yours has worked without that until now, because
everybody can write to some of these directories (`777`), set up the group first. While there is one such directory, the watcher changes
the mode of none, and says so when it starts.

## Linux, as a system service

Download the binary for your processor, `x86_64` or `arm64`, and compare its checksum:

```bash
ARCH=x86_64
curl --fail --location --remote-name "$DOWNLOADS/laradar-watcher-linux-$ARCH"
curl --fail --location --remote-name "$DOWNLOADS/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS
sudo install -m 0755 "laradar-watcher-linux-$ARCH" /usr/local/bin/laradar-watcher
```

Create a user for it, and a file for the settings that only root can read:

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin laradar-watcher
sudo install -m 0600 /dev/null /etc/laradar-watcher.env
sudoedit /etc/laradar-watcher.env
```

```ini
LARADAR_URL=https://laradar.example.com
LARADAR_TOKEN=the-token-of-the-environment
LARADAR_SPOOL=/srv/shop/storage/laradar
# Only where Laradar is reached through an HTTP proxy:
# LARADAR_PROXY=http://proxy.example.com:3128
# Only where an authority of your own signed the certificate of Laradar:
# LARADAR_CA_FILE=/etc/ssl/laradar-authority.pem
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
    image: ghcr.io/laradarapp/laradar-watcher:0.2.1        # the same as IMAGE above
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
  app's user as owner, for example with `RUN install -d -o www-data -g www-data -m 2770 storage/laradar`. `depends_on`
  lets the app's container be the first to use the volume.
- `watcher.env` holds `LARADAR_URL` and `LARADAR_TOKEN`, without quotes. Let only yourself read it: `chmod 600 watcher.env`.
- Run one watcher container for each spool. Do not scale it.
- For `LARADAR_CA_FILE`, mount the file as well: add `./authority.pem:/authority.pem:ro` to the volumes of the watcher, and
  `LARADAR_CA_FILE: /authority.pem` to its environment. The user of the container must be able to read it.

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
status 0 only if none has failed. A line before them that begins with `warning:` does not change the status.

| `failed:` | What to do |
| --- | --- |
| `… does not exist; the app has not written to the spool yet` | Open a page of the app. If that changes nothing, `LARADAR_SPOOL` names another directory than the app uses, or recording is off in the app: it needs `LARADAR_ENABLED=true` or a `LARADAR_TOKEN`, or its configuration is cached: run `php artisan optimize` |
| `cannot create …: Permission denied`, or `cannot` with `read`, `list`, `delete` or `open` | The user of the watcher may not do that in the spool. See [the shared group](#the-shared-group) |
| `the server was reached, but answered …` | See [the answers of the server](#the-answers-of-the-server) |
| `cannot reach the server: …` | The address, name resolution, a firewall or the certificate. The rest of the line says which |
| `the certificate of the server is not trusted: …` | See [what its messages mean](#what-its-messages-mean) |
| `cannot reach the proxy …`, `the proxy … answered 407 …` or `the proxy … refused the tunnel with …` | See [what its messages mean](#what-its-messages-mean). After a status of 500 or above, look at Laradar and its address, not at the rules of the proxy |
| `the server was reached through the proxy …, but answered …` | The proxy works. See [the answers of the server](#the-answers-of-the-server) |
| `through the proxy …: cannot reach the server: …` | What the rest of the line means without a proxy. For `timeout: global`, see [what its messages mean](#what-its-messages-mean) under `through the proxy …` |
| `LARADAR_URL or LARADAR_TOKEN is malformed: …` | One of them contains a character that it cannot have, such as a space |

`LARADAR_URL is not set`, or the same with another variable, means that it is missing or empty. The program then tests
nothing. The same goes for `LARADAR_PROXY cannot be used: …` and `LARADAR_CA_FILE cannot be used: …`.

With a proxy, the line about the server names it: `ok: the server accepts LARADAR_URL and LARADAR_TOKEN, through the proxy …`.

## What its messages mean

It writes to standard error, and only when something is wrong. It never writes the token or the password
of a proxy. **Whatever it reports, it deletes only batches that were confirmed with
`202`.** Over `https://` only a server whose certificate is trusted can do that; for plain `http://`, see [Limits](#limits).

| Message | Meaning |
| --- | --- |
| `waiting for …, which the app creates with its first request` | There is no spool yet. It goes on by itself once there is one |
| `batch … kept: …` | This batch was not confirmed, for the reason that follows. It is tried again after 10 seconds at most, then less and less often, up to every five minutes. A batch is reported once a minute at most |
| `cannot reach the server: …` | The server is down, or the network or certificate is at fault. With `CaUsedAsEndEntity` at the end, the server uses the certificate of an authority as its own, as `openssl req -x509` makes by default. `LARADAR_CA_FILE` does not help then: give the server a certificate that is signed by an authority |
| `cannot reach the server: …` with `received fatal alert: InternalError` in it | Seen when the host in `LARADAR_URL` was not the name that the web server of Laradar serves, which is its setting `LARADAR_ADDRESS`. Compare the two first. Other faults of that server may give the same message |
| `the certificate of the server is not trusted: …` | Neither a public authority nor one in `LARADAR_CA_FILE` signed it. Neither the token nor any event was sent to that server. If the authority is your own, `LARADAR_CA_FILE` must name a PEM file with its certificate. If it does already, compare the two: the file may hold another authority, an older certificate of the same name, or something else between its `BEGIN CERTIFICATE` lines, which is not noticed at the start. If the authority should be a public one, something between this machine and Laradar answers in its place |
| `the connection broke during the upload: …` | The connection ended before an answer arrived, so the reason is not known. The batch is sent again by itself. If every attempt ends like this, run `check`, which shows whether the server accepts the token, and then look at the limits of the proxy for time and size |
| `cannot reach the proxy …: …` | Nothing answers at the host and port of `LARADAR_PROXY`, its name is unknown, or it closed the connection without an answer. Check the address, the port, the firewall, and whether the proxy runs |
| `the proxy … answered 407. LARADAR_PROXY needs a user name and a password that it accepts` | Add the credentials to `LARADAR_PROXY`, or correct them, and restart |
| `the proxy … refused the tunnel with …. It must allow CONNECT to the host and port of LARADAR_URL` | Have the proxy allow `CONNECT` to that host and port. Many allow port 443 only |
| `the proxy … refused the tunnel with 5…. It could not reach the host and port of LARADAR_URL: Laradar may be down, or the address wrong` | The proxy works, but not its way to Laradar. Check whether Laradar runs, the address in `LARADAR_URL`, and whether the machine of the proxy can reach it |
| `through the proxy …: …` | The rest of the line means what it means without a proxy. **For a timeout, check the address, the port and the firewall of the proxy first, and then whether the proxy itself can reach Laradar.** A firewall that drops packets gives `through the proxy …: cannot reach the server: timeout: connect`, because the watcher cannot tell which of the two is silent |
| `LARADAR_PROXY cannot be used: …` | It ends. The rest of the line says which form the value must have. The value itself is not shown, because it may hold a password |
| `LARADAR_CA_FILE cannot be used: …` | It ends. The file cannot be read or is not a PEM file with certificates. One damaged certificate is enough. With `it must be the full path of a file, not its content`, the value names no file and does not begin with `/`, is longer than 255 bytes, or holds a certificate or key itself. It is not shown then, because it may hold a key. A file in DER form is not PEM: see [Before you install it](#before-you-install-it) |
| `cannot … …: …`, such as `cannot delete /srv/shop/storage/laradar/ready/…: Permission denied` | A file of the spool could not be used. See [the shared group](#the-shared-group) |
| `… problems, the first: …` | Several files of the spool could not be used. Only the first is named |
| `… was left alone: …` | This is in the spool, but neither the app nor the watcher leaves such a thing there: a link, a pipe, a directory, a file that is too large, or one with a strange name. It is neither sent nor deleted, and everything else is delivered. Find out where it came from, and move it out of the spool. Until then it counts against the limits of the app, as every file there does. It is reported once, and again after a restart |
| `….sources was left alone: not a list of chunks, so its batch is not sent` | The list of files that belongs to the batch of the same name is damaged, or something else wrote it. No file that it names is deleted, and the batch stays where it is, because the same events may go out in another one. **Keep both files,** outside the spool: if the disk damaged the list, the batch may hold events that are nowhere else |
| `….sources was left alone: this user may not read it. …` | The list belongs to another user, perhaps because the watcher ran as one before. What the app records now is delivered. The batch of the same name waits, and so do the files in `ready` from before it was made, because they may be in it. Give the files in `batches` to the user of the watcher. The rest then follows by itself |
| `every user of this machine can write to the spool …` | It works, but any user of the machine can read, change and delete what was recorded. The watcher changes no modes, because the app may depend on them. Set up [the shared group](#the-shared-group), and only then type the command in the message |
| `warning: LARADAR_URL is not encrypted, …` | The address begins with `http://` and is not that of this machine. It works all the same: see [Limits](#limits). Use `https://` wherever the network is not your own |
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
| `408` | `The server stopped waiting for the request: the connection is slow, or the server is busy` | The batch is sent again by itself. If it stays, look at the line, and at the time limits of the proxy in front of Laradar |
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
- **Everybody in the shared group is trusted with the spool.** They can read, add and delete what was recorded. The watcher opens no
  link, pipe or oversized file that they put in `ready` or `batches`, but it does follow a link in the place of one of these
  directories themselves. Have nobody in that group who does not run the app.
- **Public certificates, and those of `LARADAR_CA_FILE`.** It trusts Mozilla's list of authorities, which is inside the program, and
  the authorities in that file, but not those of the operating system. Checking cannot be turned off.
- **An outgoing proxy that opens the encrypted connection itself** is refused, unless its authority is in `LARADAR_CA_FILE`. It can then
  read the token and your events, and confirm a batch itself.
- Plain `http://` works, but then the token and your events cross the network unprotected. **Whatever answers in the
  server's place, a proxy included, can then confirm a batch with `202`, and the watcher deletes it although Laradar never received it.**
- **A line of at least 16 KiB a second (131 kbit/s) delivers any batch.** For that, a large batch gets up to about ten minutes. A
  server that accepts one and never answers holds the watcher for that long, and a power cut in that time can lose what the app
  recorded meanwhile.
- Stopping it takes up to five seconds, in which it tries to deliver what is left. The rest is sent after the next
  start.

## Releasing

Versions are independent of those of Laradar and `laradar-beacon`. The version is in `Cargo.toml`, and in
this file under [*Where to download it*](#where-to-download-it) and in the Compose example. Change all of them first.

1. Run the checks:

   ```bash
   cargo fmt --check
   cargo clippy --all-targets --locked -- -D warnings
   cargo test --locked
   ```

2. Run `bash tests/EndToEnd/run.sh` in the repository of the server, with exactly the commits of the server, the beacon
   and the watcher that belong together. It must end with `PASSED`.
3. Tag the commit and push the tag, here for version 0.1.0:

   ```bash
   git tag -a v0.1.0 -m 'laradar-watcher 0.1.0'
   git push origin v0.1.0
   ```

   The tag starts [`release.yml`](.github/workflows/release.yml), which stops if the tag does not fit the version in `Cargo.toml`.
   It builds each binary on a machine with its own processor and starts it there. Then it publishes the image, and a release
   with `laradar-watcher-linux-x86_64`, `laradar-watcher-linux-arm64`, `laradar-watcher-macos-arm64` and `SHA256SUMS`.
4. Download `SHA256SUMS` from the release, and compare it with the checksums in the log of the workflow.
5. Pin the version, its address and the three checksums in `laradar-beacon`, as its README says. `php artisan laradar:watch --check`
   in an app then downloads the released binary and tests it.

**A tag with a suffix, such as `v0.1.0-rc.1`, makes a pre-release,** with which all of this can be rehearsed. **Never move a tag.**
What is wrong in a release is corrected in the next one.

The Linux binaries come from the `Dockerfile`. The macOS binary is built with this command, which needs a Mac with an Apple
processor:

```bash
RUSTFLAGS="--remap-path-prefix=$HOME=/home --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo" \
    cargo build --release --locked --target aarch64-apple-darwin
```

Without `RUSTFLAGS`, the binary would contain the path of the builder's home directory, and with it a user name.

## Licence

MIT. See [`LICENSE`](LICENSE).
