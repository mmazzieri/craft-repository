# The server

`craft-repository-server` serves the protocol over HTTP, with the data in SQLite (one file: a personal server) or in
PostgreSQL (many accounts). Both pass the conformance suite, directly and over HTTP, in `crates/server/tests/it`.

## Running one

```sh
export CRAFT_REPOSITORY_DATABASE=/srv/craft/data.sqlite        # or postgres://user:password@host/database
craft-repository-server account add                           # prints the account number and a token
craft-repository-server token add 1                           # another token for account 1 (another device)
craft-repository-server serve --listen 127.0.0.1:8080 --threads 8
```

The database is made at the first start and migrated by later versions; a database of a newer version than the server
is refused and left as it is. The address of PostgreSQL goes in the environment rather than on the command line, where
other users of the computer could read it; the server never prints it.

The server speaks plain HTTP. A reverse proxy in front of it (Caddy, nginx) gives TLS, which the protocol requires,
and is where request logs, rate limits and a cap on connections belong. The connection to PostgreSQL is not encrypted
either: PostgreSQL runs on the same computer or on a private network.

Tokens are printed once and kept only as their SHA-256: a lost token is replaced with `token add`. How accounts are
made for other people, and how they pay, is not part of this server; a hosted service puts its own sign-in in front.

## What is in the database

| Table | Holds |
|---|---|
| `accounts` | the number of each account and its key slots, encrypted |
| `tokens` | the SHA-256 of each token, with its account |
| `space_ids` | every space id ever made, so that none is given twice |
| `spaces` | id, account, app name, sequence, horizon, key slots (encrypted) |
| `records` | space, id, version, the encrypted data or nothing for a tombstone, when a tombstone was made |
| `blobs` | space, id, the encrypted bytes |

The schema version is `PRAGMA user_version` in SQLite and the table `craft_repository_schema` in PostgreSQL.

## How it keeps the rules

The rules of the protocol are in `craft-repository-service`, the same code the in-memory reference server runs; a store
only keeps bytes, each operation in one transaction.

- **A commit is all or nothing and takes one sequence.** In PostgreSQL the commit locks the row of its space
  (`SELECT … FOR UPDATE`), checks every base, raises the sequence and writes the records; commits to other spaces go on
  at the same time. In SQLite a commit is an `IMMEDIATE` transaction, one writer at a time.
- **A page of changes is one snapshot**: a `REPEATABLE READ` transaction in PostgreSQL, a read transaction in SQLite.
- **Tombstones** are forgotten an hour after the server starts, and every hour after, once older than the 30 days of
  `tombstone_retention_days`; the horizon of their space moves to the highest version forgotten.
- **A failure of the database** answers 503 `unavailable`; the error itself goes to the log of the server, never to
  the client. A worker that lost PostgreSQL connects again at the next request.

## Limits

- Blobs are kept in the database, up to `max_blob_bytes` (64 MiB). A server with many large attachments would rather keep
  them in files or object storage: a later store can do it without changing the protocol.
- One request at a time per worker thread; `--threads` sets how many.
