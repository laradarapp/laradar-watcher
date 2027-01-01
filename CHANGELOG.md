# Changelog

What changed in each release of laradar-watcher. If `php artisan laradar:watch` runs it, the version comes with laradar-beacon and there is nothing to do here. If it
runs as a service of its own, replace the program or the image and restart it.

## 0.2.2 - 2027-01-01

Run by laradar-beacon 0.2.3.

### Added

- A warning, also in `check`, when `LARADAR_URL` is not encrypted and leads to another machine. It does not change the status of `check`.

### Fixed

- **Other users of the same machine could see what was in the spool.** The watcher now closes its directories and `watcher.lock` to everybody but the owner and
  the group, where they belong to its own user.
- Links, pipes, oversized files and damaged lists in the spool are left alone and reported once. They are neither sent nor deleted, and everything else is delivered.
- A list of a batch that the watcher may not read no longer holds up what is recorded from then on.
- The content of a certificate or key that was set as `LARADAR_CA_FILE` by mistake is never shown.

### Upgrading

- **Every process that uses the spool must be in its group before you update.** What belongs to another user, such as the web server, has to be closed by hand. See
  [The shared group](README.md#the-shared-group).
- While everybody can write to one of these directories (`777`), no mode is changed, and the watcher says so when it starts.

## 0.2.1 - 2027-01-01

Run by laradar-beacon 0.2.2.

### Added

- `LARADAR_CA_FILE` names a PEM file with the certificate of your own authority, which is trusted in addition to the public ones.

## 0.2.0 - 2027-01-01

Run by laradar-beacon 0.2.1.

### Added

- `LARADAR_PROXY` names an HTTP proxy through which the watcher reaches Laradar. Its messages say what the proxy refused. `HTTPS_PROXY` and similar
  variables are still ignored.

## 0.1.1 - 2027-01-01

Run by laradar-beacon 0.2.0.

### Fixed

- An upload that broke off was reported as a possible fault of the token. The message now says only what is known. The batch was kept and sent again before, too.

## 0.1.0 - 2026-12-31

The first release. Run by laradar-beacon 0.1.0.

- Sends what laradar-beacon recorded to a Laradar server, and deletes it only once the server has confirmed it. Batches survive outages and restarts, and are sent again with growing pauses.
- `check` tests the address, the token and the spool.
- A second watcher on the same spool refuses to start.
- Binaries for Linux (x86_64 and arm64) and macOS (arm64), an image, and a systemd unit.
