# Security policy

## Supported versions

Until 1.0, only the newest release gets security fixes. They come as a new release, so update to get them. If `php artisan laradar:watch` runs the
watcher, update laradar-beacon, which names the version.

## Reporting a vulnerability

**Please do not open a public issue.** Report it privately on GitHub: open the
[Security tab](https://github.com/laradarapp/laradar-watcher/security) of this repository and choose "Report a vulnerability". If that choice is not shown, open an issue that only
asks for a private way to report, without any detail of the fault.

Please include:

- the version of laradar-watcher, the operating system, and how it runs: by laradar-beacon, as a service, or in a container
- what somebody can do with it, and what they need for that, such as another user account on the same machine
- how to reproduce it, as short as possible
- log lines that matter, **without** the token, the password of a proxy, or the data of real people

This is a small project. Reports are read and answered as time allows.

What is known and by design stands in the README under [Limits](README.md#limits), such as what plain `http://` cannot protect and that everybody in the
shared group is trusted with the spool.

A fault in what is recorded belongs to [laradar-beacon](https://github.com/laradarapp/laradar-beacon/security), and one in the server to
[Laradar](https://github.com/laradarapp/laradar/security). If you are not sure, report it here.
