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

`Stores::from_settings` opens `MemoryThreadStore` with a SQLite snapshot file.
All thread writes keep using the in-memory implementation, then serialize the
thread map into:

```sql
create table thread_store_snapshot (
  id integer primary key check (id = 1),
  json text not null
);
```

On startup the snapshot is loaded back. This makes threads survive a restart
without requiring a local Postgres.

## Limits

- **Threads only.** Workspaces, artifacts, approvals, skills, plugins, bots,
  reviews, computers and automations still use their memory implementations.
- **Whole-map snapshot per write.** Fine for a single desktop user, not for a
  large multi-user server. It is not a transactional schema and has no partial
  updates.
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

1. Move the thread model from JSON snapshot to real tables (`threads`, `turns`,
   `items`, `runs`) with SQLite transactions.
2. Add a storage version and migration path.
3. Add SQLite implementations for workspace/artifact/approval as needed.
4. Add `roostbot web` as the local single-user entry point.
