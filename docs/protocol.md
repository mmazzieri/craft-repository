# The craft-repository protocol, version 1

A server of this protocol keeps encrypted data for the Craft apps. The apps encrypt every record, key slot and blob on
the device, with keys the server never receives; the server stores bytes, orders them and refuses writes that are based
on a state that changed. Everything a server must do is here, and `craft_repository_conformance::run` checks it.

## Terms

- **Account:** whoever holds a token. How accounts are made, how one signs in and how one pays are not part of the
  protocol: each server does them in its own way. A personal server can make tokens from its command line.
- **Space:** one document of one app (a ledger, a diary, a library). It has an id chosen by the client, the name of
  the app, a sequence number, key slots, records and blobs. A space belongs to one account.
- **Record:** an element of the document (a transaction, a day of the diary, a playlist), encrypted. It has an id
  chosen by the client, a version and, unless it was deleted, its data.
- **Sequence:** every successful commit to a space takes the next number of that space, starting from 1. The version of
  a record is the sequence of the commit that last wrote it, so versions never go back, not even after a record was
  deleted and made again.
- **Tombstone:** a deleted record. It stays, without data, so that other devices learn of the deletion. A server may
  purge tombstones older than the retention it announces; the oldest sequence it can still answer from is its
  **horizon**.
- **Key slots:** an opaque value, versioned, kept for the account and for each space. The apps keep there the keys
  wrapped with the user's passphrase, recovery key or passkey.
- **Blob:** an encrypted file too large for a record (an attachment), named by the SHA-256 of its bytes.

## Requests

HTTPS. Bodies are JSON in UTF-8, except blobs, which are raw bytes. Binary values inside JSON (record data, key slots)
are base64url without padding. Every request but `GET /v1/info` carries `Authorization: Bearer <token>`.

Ids are lowercase hexadecimal: a space id has 32 digits (128 bits), a record id and a blob id 64 (256 bits). An app
name is 1 to 32 characters of `a-z`, `0-9` and `-`, starting with a letter. A client makes ids at random, or, when an id
would tell something (the date of a diary day), with an HMAC under a key of the space.

Unknown fields in a request are ignored; a client ignores unknown fields in an answer.

### Errors

An error is a status and a body `{"error": "<code>", "message": "<text for people>"}`, with more fields where said.

| Status | Code | When |
|---|---|---|
| 400 | `bad_request` | malformed JSON, a bad id, a value that is not allowed |
| 401 | `unauthorized` | no token, or a token the server does not know |
| 404 | `not_found` | no such route, space or blob, or a space of another account |
| 405 | `method_not_allowed` | the route exists with other methods |
| 409 | `conflict` | a write based on a state that changed, or an id already taken |
| 410 | `history_gone` | changes asked from before the horizon; the body has `horizon` |
| 413 | `too_large` | over a limit of `/v1/info` |
| 429 | `rate_limited` | the server wants the client to slow down |
| 503 | `unavailable` | the server cannot answer now (its database is down, say); the client tries again later |

A server never answers with a status of 500 because of what a request contained.

## Routes

### `GET /v1/info`

No token. `{"protocol": 1, "limits": {...}, "tombstone_retention_days": 30, "features": []}`.

| Limit | Meaning |
|---|---|
| `max_record_bytes` | the data of one record, decoded |
| `max_commit_records` | records in one commit |
| `max_commit_bytes` | the data of one commit, decoded |
| `max_blob_bytes` | one blob |
| `max_page_records` | records in one answer of `changes` |

`features` names optional additions; version 1 has none.

### `GET /v1/spaces`, `POST /v1/spaces`

`GET` lists the spaces of the account: `{"spaces": [{"id", "app", "seq"}]}`, `seq` being the last sequence (0 for a new
space).

`POST` with `{"id", "app"}` makes a space and answers 201 with the same object and `"seq": 0`. An id in use, or used
before and deleted, by any account, gives 409.

### `DELETE /v1/spaces/{space}`

Deletes the space with its records, keys and blobs: 204. Its id is not given again.

### `GET /v1/spaces/{space}/changes?since=N&limit=L`

The records whose version is greater than `N` (default 0), oldest first, each once with its present state:

```json
{"records": [{"id": "…", "version": 7, "deleted": false, "data": "…"},
             {"id": "…", "version": 9, "deleted": true}],
 "seq": 9, "more": false}
```

- A page holds at most `L` records (default and cap: `max_page_records`), except that **a page never splits a commit**:
  the records of one sequence come in the same answer, even beyond `L`. So a client always sees a commit whole.
- `seq` is where the client goes on from: the sequence of the last record given when `more` is true, otherwise the last
  sequence of the space. The client asks again with `since=seq` while `more` is true.
- With `0 < N < horizon` the answer is 410 with `horizon`: deletions the client has not seen are gone, and it reads the
  space again from `since=0`. `since=0` is always answered; it gives the tombstones still kept too.

### `POST /v1/spaces/{space}/commit`

```json
{"records": [{"id": "…", "base": 0, "data": "…"},
             {"id": "…", "base": 7, "data": "…"},
             {"id": "…", "base": 9, "deleted": true}]}
```

Writes **all the records or none**. `base` is the version the client started from: 0 for a record that does not exist
(or whose tombstone was purged), the version of a tombstone to make a deleted record again. Each entry has `data` or
`"deleted": true`, never both. A deletion needs a record that exists and is not deleted.

- Every `base` matches: the commit takes the next sequence `S`, every record gets version `S`, and the answer is
  `{"seq": S, "records": [{"id", "version": S}]}`.
- Any `base` does not match: nothing is written, and the answer is 409 with
  `"conflicts": [{"id", "version", "deleted"}]` for each record that did not match, `version` 0 when the record does
  not exist.
- An empty commit, an id twice, a bad id or bad base64 give 400; over the limits, 413.

Commits to one space are applied one at a time, in the order of their sequences.

### `GET /v1/keys`, `PUT /v1/keys`, and the same under `/v1/spaces/{space}/keys`

`GET` answers `{"version", "data"}`, or 404 if nothing was put yet. `PUT` with `{"base", "data"}` replaces the value if
`base` is the present version (0 for the first time) and answers `{"version"}`, the next number; otherwise 409 with the
present `version`. Key slots are never deleted except with their space or account.

### `PUT /v1/spaces/{space}/blobs/{blob}`, `GET`, `DELETE`

`PUT` with the raw bytes keeps them if their SHA-256 is the id (otherwise 400): 201, or 200 if the blob was there
already. `GET` gives the bytes as `application/octet-stream`; `DELETE` answers 204. A missing blob is 404. Records say
which blobs they use; the client deletes a blob it no longer needs.

### `GET /v1/export`

Everything the server keeps for the account, for leaving the server:

```json
{"protocol": 1, "keys": {"version", "data"},
 "spaces": [{"id", "app", "seq", "keys": {...}, "records": [...], "blobs": ["<id>", …]}]}
```

`keys` is absent where nothing was put. Records are given as in `changes` from 0. Blobs are listed and fetched one by
one. An app decrypts the export on the device, and can load it into another server: the same space ids, records with
`base` 0, key slots with `base` 0.

### `DELETE /v1/account`

Deletes the account, its spaces, records, keys and blobs: 204. Its tokens stop working.

## What a server sees

Account, tokens, addresses and times of requests; which apps an account uses and how many spaces it has; for each space
how many records it has, their padded sizes and when each one changes; the sizes of blobs. Not their content. Clients
pad records and blobs to fixed sizes so that sizes say little.

## Versions

A server announces `protocol: 1`. Additions that older clients can ignore are named in `features`; anything else is
version 2 under `/v2`.
