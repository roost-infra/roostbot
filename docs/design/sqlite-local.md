# SQLite local mode

## Status

Implemented: local `roostbot web` entry point plus thread-history persistence.
It is intentionally a **local, single-process** store, not a replacement for
Postgres.

## What it does

When both are true:

```text
DATABASE_URL is unset
ROOSTBOT_SQLITE_PATH is set
```

`Stores::from_settings` opens `MemoryThreadStore` with a SQLite file. All thread
writes keep using the in-memory implementation, then upsert **only the changed
thread** into normalized tables:

```sql
threads(id, owner, thread_json, updated_at, next_seq, running, archived, deleted_at, stamps)
turns(thread_id, turn_id, data_json)
items(thread_id, item_id, seq, data_json)
```

On startup the tables are loaded back. This makes threads survive a restart
without requiring a local Postgres.

## Limits

- **Threads only.** Workspaces, artifacts, approvals, skills, plugins, bots,
  reviews, computers and automations still use their memory implementations.
- **JSON payload columns.** Threads/turns/items have indexed keys and separate
  rows, but the event payload remains JSON; this is not the final SQL schema.
- **Whole changed thread is rewritten.** Fine for a single desktop user, not for
  a large multi-user server.
- **Single process.** Two processes writing the same file can overwrite each
  other; there is no WAL-based coordination yet.
- **No migrations.** The snapshot format is the serialized memory model; changing
  that model needs a version field or an explicit migration.
- **No worker.** Background jobs/automations still need Postgres and the worker.

## Local web entry point

```bash
cargo run -p roostbot-server --bin roostbot -- web
```

It binds `127.0.0.1:0`, serves `apps/web/dist` (or `ROOSTBOT_WEB_DIR`), opens
the browser, and defaults to:

```text
ROOSTBOT_FRAMES=memory
ROOSTBOT_DATA_DIR=./data
ROOSTBOT_SQLITE_PATH=<data>/roostbot.sqlite
```

## Next steps

1. Move the JSON payload columns to typed columns, and add the `runs` table.
2. Add a storage version and migration path.
3. Add SQLite implementations for workspace/artifact/approval as needed.
4. Add `roostbot web` as the local single-user entry point.
