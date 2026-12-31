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
| `execution_id` | string | UUIDv7 of the execution during which the record was made. All records of an execution share it |

An **execution** is one request, job attempt, command or scheduled task. Work that runs synchronously inside an
execution, such as a job on the `sync` connection or a command that the application calls itself, belongs to that
execution. A trace is a chain of executions that caused each other, such as a request and the jobs it queued.


- Changes are additive. Readers ignore fields they do not know.
- Records of an unknown version or type are forwarded, never dropped. The watcher and the ingest
  endpoint do not look at records at all.
- The beacon writes the fields above first and then those of the type, in the order of its table, with
  slashes and non-ASCII characters unescaped. Readers must accept any valid JSON encoding of the same object.
- *Max* is the longest text the beacon writes, in bytes of UTF-8 before JSON encoding. It cuts longer text at
  the end, on a character boundary. Readers do not enforce it: only the limit on a whole record applies to them.
- `attempt`, `server`, `frames`, and `execution_type` and `execution_name` of every type but `log`, are read more leniently than all
  other fields. A reader limits them to their maximum, and treats a value that it cannot use there as absent. It never refuses the
  record for it, because earlier readers accepted anything under these names. Of `frames` it leaves out each entry that is not an
  object with all four fields of a frame, each of its type, and keeps the others.
- **`execution_type` and `execution_name` name the execution during which the record was made,** with the same values as a log line of
  that execution. A job that a worker runs names itself, and one that runs synchronously names the execution around it. They are
  the last fields of every type that has them. `request`, `command` and `scheduled_task` are executions with a name of their own, and `user`
  has neither field.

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
| `server` | string | 255 | no | Host name of the machine, or the name that the application sets. Absent: not recorded |

The raw URL is deliberately absent, because it can carry secrets such as a password reset token.
Request bodies, request headers and query strings are never recorded.

#### `query`, version 1

One database query that succeeded. `timestamp` is the start of the query.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `duration` | integer | | yes | Microseconds the query took |
| `sql` | string | 32,768 | yes | The SQL with its placeholders. Bound values are never recorded |
| `connection` | string | 255 | yes | Name of the database connection |
| `execution_type` | string | 64 | no | As in `log`. Absent: not recorded |
| `execution_name` | string | 2,100 | no | As in `log`. Empty: a request without a known route. Absent: not recorded |

#### `outgoing_request`, version 1

One request made with Laravel's HTTP client. Every retry and every redirect is a record of its own.
`timestamp` is the start of the call.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `duration` | integer | | yes | Microseconds until the response or the failure |
| `host` | string | 255 | yes | The host alone, without scheme, user info, port, path or query string |
| `status` | integer | | yes | HTTP status of the response. `0` means that there was no response |
| `execution_type` | string | 64 | no | As in `log`. Absent: not recorded |
| `execution_name` | string | 2,100 | no | As in `log`. Empty: a request without a known route. Absent: not recorded |

An outgoing request carries only its host, for the same reason that a request carries no raw URL.

#### `exception`, version 1

One reported exception. `timestamp` is the time of the report.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `class` | string | 512 | yes | The class as PHP's `get_debug_type()` names it, so an anonymous class has no path in it |
| `message` | string | 8,192 | yes | The message, which may be empty |
| `file` | string | 1,024 | yes | File of the location |
| `line` | integer | | yes | Line of the location |
| `handled` | boolean | | yes | `false` when the HTTP kernel, the routing pipeline, the console kernel, the queue worker, the scheduler or the framework's error handler reported it, `true` for any other report |
| `user` | string | 255 | no | Id of the signed-in user. Absent or empty for a guest |
| `frames` | list of objects | 65,536 | no | The stack, from where the exception was thrown outwards, as below: at most 50 frames. Its maximum counts the encoded JSON. Absent: not recorded |
| `execution_type` | string | 64 | no | As in `log`. Absent: not recorded |
| `execution_name` | string | 2,100 | no | As in `log`. Empty: a request without a known route. Absent: not recorded |

**The location** is the first frame, starting where the exception was thrown, whose file is

- outside the application's `vendor/` directory, and
- not an entry script: not directly in the application's `public/` directory, and not `artisan`.

For an `Illuminate\View\ViewException`, the frames are those of the exception it wraps, through any further
`ViewException`, because its own frames do not include the view.

Code without a file, such as the closure of a cached route, never qualifies. If it is where the exception was thrown
and no frame qualifies, `file` is `closure`.

If no frame qualifies, the location is where the exception was thrown. `file` is relative to the application's
base path, such as `app/Actions/PlaceOrder.php`. For a file outside the base path it is the file name alone.

**A frame** is a place and the function that contains it. Its four fields are always written, in this order, and there is never another:

| Field | Type | Max | Meaning |
| --- | --- | --- | --- |
| `file` | string | 1,024 | Relative to the application's base path, or the file name alone outside it. `closure` for the closure of a cached route. Empty inside PHP itself |
| `line` | integer | | Line in the file, `0` inside PHP itself |
| `class` | string | 512 | Class of the function, named as in `class` above. Empty for a plain function, and outside any function |
| `function` | string | 255 | Name of the function, `{closure}` for every closure. Empty outside any function |

- The first frame is where the exception was thrown. For an `ErrorException`, which PHP's warnings become, its class and function are
  empty, because the trace then begins with the error handler and does not tell which function contains the place. They are empty for
  a `ParseError` too, whose place is the file that could not be read, and not in the function that loaded it.
- When PHP itself threw the exception, such as for `new DateTime('nonsense')`, the first frame names the built-in function that was
  called there, and not the function that contains the place.
- For an `Illuminate\View\ViewException` the frames are those of the exception it wraps, as for the location. Other previous exceptions
  have no frames in the record.
- Frames that would take the encoded list over 65,536 bytes are left out, from the outer end.
- **Arguments, objects, local variables and lines of source code are never recorded.**

**The message of a query error** is `SQLSTATE[<code>]`, a space, and the SQL with its placeholders. The driver's
own text is never recorded, because it can quote values. This also applies to an exception that has a query error
among its previous exceptions.

**The message of an exception that quotes a command line or a job's name** is rebuilt too, also when the exception is
among the previous ones. *Names* below defines the names.

| Exception | Message |
| --- | --- |
| A scheduled command that failed | `Scheduled command [<task name>] failed with exit code [<n>].` |
| Any exception of Symfony's console component | `The command could not be run as it was called.` |
| A job that timed out | `<job class> has timed out.` |
| A job that was attempted too often | `<job class> has been attempted too many times.` |

In the last two, `A job` stands for a class that is not known.

#### `cache_event`, version 1

`timestamp` is the time of the event.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `event` | string | | yes | `hit`, `miss`, `write`, `delete`, `write_failed` or `delete_failed` |
| `key` | string | 1,024 | yes | The cache key. The cached value is never recorded |
| `execution_type` | string | 64 | no | As in `log`. Absent: not recorded |
| `execution_name` | string | 2,100 | no | As in `log`. Empty: a request without a known route. Absent: not recorded |

#### `log`, version 1

`timestamp` is the time of the log line.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `level` | string | 64 | yes | The level as given, such as `warning` |
| `message` | string | 8,192 | yes | The message, which may be empty |
| `context` | object | 65,536 | yes | The context, `{}` when empty. Its maximum counts the encoded JSON |
| `execution_type` | string | 64 | yes | The kind of execution that wrote the line: `request`, `job`, `command` or `scheduled_task` |
| `execution_name` | string | 2,100 | yes | For a request its method and route pattern, such as `GET /products/{product}`, or empty when no route is known yet. For the others the job's class, the command's name or the task's name |

- **A redacted value** is the string `[redacted]`. It replaces the whole value of a key whose name marks it as
  secret, at any depth, even when that value is an object or a list.
- **An oversized context** is never cut. It is replaced whole by
  `{"_laradar":"context too large","bytes":70123}`. `bytes` is what the beacon had counted when it stopped reading the
  context. It is always more than 65,536, and the whole context may be larger. Text counts with its length before
  anything is removed from it, and the value of a secret key counts as `[redacted]`.
- A log line whose context holds an exception with a rebuilt message has that message, as defined for `exception`.

#### `user`, version 1

The user who was signed in when the execution ended. A guest has no such record. `timestamp` is the end of the execution.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `id` | string | 255 | yes | Id of the user, never empty |
| `name` | string | 255 | yes | Name, which may be empty |
| `username` | string | 255 | yes | Username or email address, which may be empty |

#### `queued_job`, version 1

One job put on a queue. A job that runs synchronously is never queued and has no such record. `timestamp` is the time
when it was queued.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `job_id` | string | 255 | yes | The UUID in the job's payload. Every attempt of the job has the same |
| `class` | string | 512 | yes | The job's class, as *Names* defines it |
| `queue` | string | 255 | yes | The queue, as *Names* defines it |
| `execution_type` | string | 64 | no | As in `log`. Absent: not recorded |
| `execution_name` | string | 2,100 | no | As in `log`. Empty: a request without a known route. Absent: not recorded |

#### `job_attempt`, version 1

One attempt to run a job, whether on a queue or synchronously. `timestamp` is the start of the attempt.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `duration` | integer | | yes | Microseconds the attempt took |
| `job_id` | string | 255 | yes | As in `queued_job` |
| `class` | string | 512 | yes | As in `queued_job` |
| `queue` | string | 255 | yes | As in `queued_job` |
| `outcome` | string | | yes | `processed`, `released` when the job went back to its queue, or `failed` |
| `attempt` | integer | 4,294,967,295 | no | Number of the attempt, 1 for the first. Absent: not recorded, or the queue driver would have to ask over the network |
| `server` | string | 255 | no | Host name of the machine, or the name that the application sets. Absent: not recorded |
| `execution_type` | string | 64 | no | As in `log`. Absent: not recorded |
| `execution_name` | string | 2,100 | no | As in `log`. Empty: a request without a known route. Absent: not recorded |

#### `command`, version 1

One run of an artisan command. A command called by another execution has no such record, and neither have commands that
only run other work, such as `queue:work` and `schedule:run`. `timestamp` is the start.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `duration` | integer | | yes | Microseconds the command took |
| `name` | string | 512 | yes | The command's name, as *Names* defines it |
| `outcome` | string | | yes | `successful` for the exit code 0, otherwise `failed` |
| `server` | string | 255 | no | Host name of the machine, or the name that the application sets. Absent: not recorded |

#### `scheduled_task`, version 1

One run of a scheduled task. `timestamp` is the start. For a task that ran in the background it is the end, and for a
skipped one the time when it was skipped.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `duration` | integer | | no | Microseconds the task took. **Absent**, never 0, for a task that ran in the background or was skipped |
| `name` | string | 512 | yes | The task's name, as *Names* defines it |
| `expression` | string | 255 | yes | The cron expression, such as `*/5 * * * *` |
| `outcome` | string | | yes | `processed`, `failed`, or `skipped` when it was filtered out or its previous run was still going |
| `server` | string | 255 | no | Host name of the machine, or the name that the application sets. Absent: not recorded |

#### `mail`, version 1

One message that was sent. `timestamp` is the start of sending.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `duration` | integer | | yes | Microseconds the sending took |
| `class` | string | 512 | yes | Class of the mailable, or of the notification that sent it. Empty for a message without either |
| `execution_type` | string | 64 | no | As in `log`. Absent: not recorded |
| `execution_name` | string | 2,100 | no | As in `log`. Empty: a request without a known route. Absent: not recorded |

The subject, the addresses and the content are never recorded.

#### `notification`, version 1

One notification sent through one channel. `timestamp` is the start of sending.

| Field | Type | Max | Required | Meaning |
| --- | --- | --- | --- | --- |
| `duration` | integer | | yes | Microseconds the sending took |
| `class` | string | 512 | yes | Class of the notification |
| `channel` | string | 255 | yes | The channel, such as `mail` |
| `execution_type` | string | 64 | no | As in `log`. Absent: not recorded |
| `execution_name` | string | 2,100 | no | As in `log`. Empty: a request without a known route. Absent: not recorded |

Who received it, the route and the content are never recorded. A notification by mail also has a `mail` record.

#### Names

**No argument or option of a command appears in any record.** Names are therefore made from as little as possible.

| What | Rule |
| --- | --- |
| Class of a job | `data.commandName` in the payload, or else the class in `job`. For Laravel's own wrappers (`CallQueuedListener`, `SendQueuedMailable`, `SendQueuedNotifications`, `BroadcastEvent`, `CallQueuedClosure` and the console's `QueuedCommand`) it is the payload's `displayName`. A closure is `Closure (file.php:12)`, without a name that the application gave it. A queued command follows the rule for commands. The name of an anonymous class ends before its NUL. A `displayName()` of the application is never used |
| Queue | The name that the connection uses, so the default queue has its real name. It has no `queues:` before it, and only the last path segment of a URL is kept. `queued_job` and `job_attempt` agree on it |
| Command | The name of the command. In a shell line, the first word after the artisan binary, if it starts with a letter and has only letters, digits, `:`, `.`, `_` and `-`. Otherwise `artisan` |
| Scheduled task | For an artisan command its name, never its description. For a job its class. For any other shell command the file name of the program, after any leading `NAME=value`, or `Shell command` without one. For a closure its description, or `Callback` without one |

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
| `chunk-all-types.ndjson` | A chunk of the nine records of one signed-in request: `cache_event`, `query`, `log`, `exception`, `request`, `user` and `outgoing_request`. It has two `outgoing_request` records, the second without a response, and two `log` records: one with an empty context, and one whose context holds a redacted value and non-ASCII text. The second `outgoing_request` does not say what ran it |
| `chunk-background.ndjson` | A chunk of 14 records of ten executions in one trace: a `queued_job`; a `job_attempt` and a `command` with each outcome; a `scheduled_task` with a duration, one that ran in the background and one that was skipped; a `mail` with a class and one without; a `notification`; a `log` written during a scheduled task; and the `exception` of a job that timed out. The `queued_job` names a request that has no record here, and the `mail` without a class does not say what ran it |
| `batch.ndjson` | `chunk-requests.ndjson`, then `chunk-no-final-newline.ndjson`, then the added newline |
| `batch.ndjson.gz` | `batch.ndjson`, compressed |
| `ingest-request.json` | The method, path, batch id and SHA-256 with which `batch.ndjson.gz` is sent |

`chunk-requests.ndjson`, `chunk-no-final-newline.ndjson` and the batch have no `server`, as an earlier beacon writes them.

The sample chunk names are not UUIDs, so their order in the batch is the one stated here, not
file-name order.
