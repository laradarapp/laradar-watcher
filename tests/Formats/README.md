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

Every record carries `v`, its format version, and `type`.

- Changes are additive. Readers ignore fields they do not know.
- Records of an unknown version or type are forwarded, never dropped. The watcher and the ingest
  endpoint do not look at records at all.

#### `request`, version 1

All fields are required.

| Field | Type | Meaning |
| --- | --- | --- |
| `v` | integer | Format version, `1` |
| `type` | string | `request` |
| `timestamp` | integer | Start of the request, in microseconds since the Unix epoch, UTC |
| `trace_id` | string | UUIDv7 of the trace |
| `execution_id` | string | UUIDv7 of this request |
| `duration` | integer | Microseconds from the start until the response was ready |
| `method` | string | HTTP method |
| `domain` | string | The route's own domain pattern, or empty. Never the `Host` header |
| `path` | string | The route pattern, such as `/products/{product}`. Empty when no route matched |
| `status` | integer | HTTP status of the response |

The raw URL is deliberately absent, because it can carry secrets such as a password reset token.
Request bodies, request headers and query strings are never recorded.

The beacon writes the fields in the order above, with slashes and non-ASCII characters unescaped.
Readers must accept any valid JSON encoding of the same object.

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
| `batch.ndjson` | `chunk-requests.ndjson`, then `chunk-no-final-newline.ndjson`, then the added newline |
| `batch.ndjson.gz` | `batch.ndjson`, compressed |
| `ingest-request.json` | The method, path, batch id and SHA-256 with which `batch.ndjson.gz` is sent |

The sample chunk names are not UUIDs, so their order in the batch is the one stated here, not
file-name order.
