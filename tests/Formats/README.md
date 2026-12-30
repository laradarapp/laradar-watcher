# Laradar formats

This document specifies the two formats that connect Laradar's three repositories:

- the **spool**, a directory on the monitored host that `laradar-beacon` writes and
  `laradar-watcher` reads;
- the **ingest request**, which `laradar-watcher` sends to the Laradar server.

The server repository owns this directory. `laradar-beacon` and `laradar-watcher` carry an exact copy
at `tests/Formats/`, and all three test against `fixtures/`. A change starts here and is then copied:

```bash
cp -R /path/to/laradar/tests/Formats/. tests/Formats/
```

Sizes use binary units: 1 KB is 1,024 bytes, 1 MB is 1,024 KB and 1 GB is 1,024 MB.

## Spool

The default location is `storage/laradar` in the monitored application.

| Path | Written by | Meaning |
| --- | --- | --- |
| `.gitignore` | Beacon | Contains `*`, so the spool is never committed |
| `tmp/` | Beacon | Files being written. Never read by the watcher |
| `ready/` | Beacon, by rename | Complete chunks |
| `batches/` | Watcher | Sealed, compressed batches awaiting delivery |
| `usage` | Beacon | Result of the last spool measurement. The watcher leaves it alone |
| `watcher.lock` | Watcher | An exclusive `flock` on it is held while a watcher runs. It is never deleted, and the beacon leaves it alone |

The application's users and the watcher share write access through a common group, so the spool root
and its directories are group-writable and setgid. Whichever program creates a directory sets that mode
explicitly, whatever the umask.

### Chunks

A chunk is a file of records: newline-delimited JSON in UTF-8, one JSON object per line.

- It is named `<uuidv7>.ndjson`, with a new UUIDv7 for every chunk, because a rename silently replaces
  an existing file and several containers may share the spool.
- It is written to `tmp/`, checked to contain every byte, and then renamed into `ready/`. After a short
  write the temporary file is deleted instead.
- It is readable by the group, with mode `0640` whatever the umask, and gets that mode before the rename.
- An event is accepted on the monitored host once its chunk is in `ready/`.

A reader must not assume that the last line of a chunk ends with a newline. Readers skip empty lines.

### Usage

The beacon measures the spool and leaves the result in `usage`, where every process of the application can
read it.

- Its content is one word and a newline: `ok`, `files` when the limit on the number of files is reached, or
  `bytes` when the limit on their size is reached. Any other content reads as `ok`.
- Its modification time is the time of the last check, or of the last claim. A process claims a check by
  writing the previous word again before it starts counting.
- It is replaced by renaming a file from `tmp/`, never edited. Like a chunk, it has mode `0640` before the
  rename.
- The limits count the files in `ready/` and `batches/`.

### Records

Every record starts with these fields, all required.

| Field | Type | Meaning |
| --- | --- | --- |
| `v` | integer | Format version of the record's type. It is `1` for every type below |
| `type` | string | The record's type |
| `timestamp` | integer | Microseconds since the Unix epoch, UTC. Each type states which moment it is |
| `trace_id` | string | UUIDv7 of the trace |
| `execution_id` | string | UUIDv7 of the request during which the record was made. All records of a request share it |

- Changes are additive. Readers ignore fields they do not know.
- Records of an unknown version or type are forwarded, never dropped. The watcher and the ingest
  endpoint do not look at records at all.
- The beacon writes the fields above first and then those of the type, in the order of its table, with
  slashes and non-ASCII characters unescaped. Readers must accept any valid JSON encoding of the same object.
- *Max* is the longest text the beacon writes, in bytes of UTF-8 before JSON encoding. It cuts longer text at
  the end, on a character boundary. Readers do not enforce it: only the limit on a whole record applies to them.

#### `request`, version 1

`timestamp` is the start of the request.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `duration` | integer | | yes | Microseconds from the start until the response was ready |
| `method` | string | | yes | HTTP method |
| `domain` | string | 255 | yes | The route's own domain pattern, or empty. Never the `Host` header |
| `path` | string | 2,048 | yes | The route pattern, such as `/products/{product}`. Empty when no route matched |
| `status` | integer | | yes | HTTP status of the response |
| `user` | string | 255 | no | Id of the signed-in user. Absent or empty for a guest |

The raw URL is deliberately absent, because it can carry secrets such as a password reset token.
Request bodies, request headers and query strings are never recorded.

#### `query`, version 1

One database query that succeeded. `timestamp` is the start of the query.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `duration` | integer | | yes | Microseconds the query took |
| `sql` | string | 32,768 | yes | The SQL with its placeholders. Bound values are never recorded |
| `connection` | string | 255 | yes | Name of the database connection |

#### `outgoing_request`, version 1

One request made with Laravel's HTTP client. Every retry and every redirect is a record of its own.
`timestamp` is the start of the call.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `duration` | integer | | yes | Microseconds until the response or the failure |
| `host` | string | 255 | yes | The host alone, without scheme, user info, port, path or query string |
| `status` | integer | | yes | HTTP status of the response. `0` means that there was no response |

An outgoing request carries only its host, for the same reason that a request carries no raw URL.

#### `exception`, version 1

One reported exception. `timestamp` is the time of the report.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `class` | string | 512 | yes | The class as PHP's `get_debug_type()` names it, so an anonymous class has no path in it |
| `message` | string | 8,192 | yes | The message, which may be empty |
| `file` | string | 1,024 | yes | File of the location |
| `line` | integer | | yes | Line of the location |
| `handled` | boolean | | yes | `false` when the HTTP kernel, the routing pipeline or the framework's error handler reported it, `true` for any other report |
| `user` | string | 255 | no | Id of the signed-in user. Absent or empty for a guest |

**The location** is the first frame, starting where the exception was thrown, whose file is

- outside the application's `vendor/` directory, and
- not an entry script: not directly in the application's `public/` directory, and not `artisan`.

For an `Illuminate\View\ViewException`, the frames are those of the exception it wraps, through any further
`ViewException`, because its own frames do not include the view.

Code without a file, such as the closure of a cached route, never qualifies. If it is where the exception was thrown
and no frame qualifies, `file` is `closure`.

If no frame qualifies, the location is where the exception was thrown. `file` is relative to the application's
base path, such as `app/Actions/PlaceOrder.php`. For a file outside the base path it is the file name alone.

**The message of a query error** is `SQLSTATE[<code>]`, a space, and the SQL with its placeholders. The driver's
own text is never recorded, because it can quote values. This also applies to an exception that has a query error
among its previous exceptions.

#### `cache_event`, version 1

`timestamp` is the time of the event.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `event` | string | | yes | `hit`, `miss`, `write`, `delete`, `write_failed` or `delete_failed` |
| `key` | string | 1,024 | yes | The cache key. The cached value is never recorded |

#### `log`, version 1

`timestamp` is the time of the log line.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `level` | string | 64 | yes | The level as given, such as `warning` |
| `message` | string | 8,192 | yes | The message, which may be empty |
| `context` | object | 65,536 | yes | The context, `{}` when empty. Its maximum counts the encoded JSON |
| `execution_type` | string | 64 | yes | What wrote the line. Only `request` for now |
| `execution_name` | string | 2,100 | yes | Method and route pattern, such as `GET /products/{product}`. Empty when no route is known yet |

- **A redacted value** is the string `[redacted]`. It replaces the whole value of a key whose name marks it as
  secret, at any depth, even when that value is an object or a list.
- **An oversized context** is never cut. It is replaced whole by
  `{"_laradar":"context too large","bytes":70123}`. `bytes` is what the beacon had counted when it stopped reading the
  context. It is always more than 65,536, and the whole context may be larger. Text counts with its length before
  anything is removed from it, and the value of a secret key counts as `[redacted]`.
- A log line whose context holds a query error has that error's message, as defined for `exception`.

#### `user`, version 1

The user who was signed in when the request ended. A guest has no such record. `timestamp` is the end of the request.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `id` | string | 255 | yes | Id of the user, never empty |
| `name` | string | 255 | yes | Name, which may be empty |
| `username` | string | 255 | yes | Username or email address, which may be empty |

### Batches

A batch is the content of one or more chunks, concatenated in file-name order and compressed as a single
gzip member. When a chunk does not end with a newline, one is added after it. This applies to **every**
chunk, the last one included.

A batch id is a new UUIDv7. It is fixed when the batch is sealed and never changes across retries.

| File in `batches/` | Content |
| --- | --- |
| `<batch id>.sources` | The names of the source chunks, one per line |
| `<batch id>.gz` | The compressed batch |

Sealing happens in this order:

1. Write the list of source chunks to `batches/<batch id>.sources` and fsync it.
2. Write the compressed batch to a temporary file, fsync it, rename it to `batches/<batch id>.gz` and
   fsync the directory.
3. Delete the source chunks and fsync `ready/`.
4. Delete the `.sources` file.

**Only a batch without a `.sources` file may be sent.**

## Ingest request

`POST /api/v1/ingest`

| Part | Value |
| --- | --- |
| `Authorization` | `Bearer <environment token>` |
| `Laradar-Batch-Id` | The batch id, identical on every retry |
| `Laradar-Content-SHA256` | SHA-256 of the body exactly as sent, compressed, in hexadecimal |
| Body | The bytes of `<batch id>.gz` |

The environment is always the one the token belongs to. Nothing in the body can change it.

| Status | Meaning |
| --- | --- |
| `202` | The hash matched, and the batch is stored durably on the Laradar host |
| `400` | The batch id or hash header is missing or malformed |
| `401` | The token is missing or unknown |
| `413` | The body is over 9 MB. A proxy in front of Laradar may answer this too |
| `422` | The body does not match the hash |
| `503` | Laradar cannot accept batches for now, because PostgreSQL is unreachable or disk space is low |

**Only exactly `202` confirms a batch.** On any other outcome, including other `2xx` statuses, redirects
and timeouts, the watcher keeps the batch and sends it again later. Redirects are not followed.

A breaking change to this request uses a new path.

### Probe

`GET /api/v1/ingest`, with the same `Authorization` header, checks the address and the token without sending
a batch.

| Status | Meaning |
| --- | --- |
| `204` | The token is valid |
| `401` | The token is missing or unknown |
| `503` | PostgreSQL is unreachable |

Low disk space does not change the answer. `204` never confirms a batch.

## Size limits

| Limit | Value |
| --- | --- |
| Record | 256 KB |
| Chunk | 1 MB plus one record |
| Batch | 8 MB uncompressed, or 10 seconds, whichever comes first. A batch is sealed before a chunk would take it over |
| Request body | 9 MB |
| Decompressed body | 16 MB |

## Fixtures

| File | Content |
| --- | --- |
| `chunk-requests.ndjson` | A chunk of three records: a matched `GET` (200), a matched `POST` on a route with a domain (422), and an unmatched `GET` (404) with an empty `path` |
| `chunk-no-final-newline.ndjson` | A chunk of one record that does not end with a newline |
| `chunk-all-types.ndjson` | A chunk of the nine records of one signed-in request, with every type. It has two `outgoing_request` records, the second without a response, and two `log` records: one with an empty context, and one whose context holds a redacted value and non-ASCII text |
| `batch.ndjson` | `chunk-requests.ndjson`, then `chunk-no-final-newline.ndjson`, then the added newline |
| `batch.ndjson.gz` | `batch.ndjson`, compressed |
| `ingest-request.json` | The method, path, batch id and SHA-256 with which `batch.ndjson.gz` is sent |

The sample chunk names are not UUIDs, so their order in the batch is the one stated here, not
file-name order.
