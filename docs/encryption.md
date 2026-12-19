# Encryption

What `craft-repository-client` sends to a server is encrypted with keys that only the user holds. This page says how,
and what it protects against. The protocol itself is in [protocol.md](protocol.md).

## Keys

| Key | What it is | Where it is kept |
|---|---|---|
| Account key | 32 random bytes, made on the first device | on the server only wrapped, in the slots of `/v1/keys` |
| Passphrase key | Argon2id of the passphrase with a random salt of 16 bytes | nowhere: derived when needed |
| Recovery key | 32 random bytes, shown once as 54 characters to write down | with the user |
| Space key | 32 random bytes for each space | on the server only wrapped with the account key, in `/v1/spaces/{space}/keys` |
| Record key, id key | derived from the space key with HKDF-SHA256 | nowhere: derived when needed |

- The account key is wrapped twice, once with the passphrase key and once with a key derived from the recovery key.
  Either opens it. A new passphrase rewrites its slot only; a new recovery key replaces the old one, which stops working.
- One account key opens every space of the account, of every app, so one passphrase and one recovery key are enough.
- Slots of kinds this version does not know (a passkey, later) are kept as they are when the others change.

## Sealing

Every key, slot and record is sealed with XChaCha20-Poly1305: one byte of format (1), a random nonce of 24 bytes, the
ciphertext and its tag of 16 bytes. The associated data binds a sealed value to its place:

| Value | Associated data |
|---|---|
| account key in a slot | `account slot`, the kind of slot |
| space key | `space key`, the space id |
| record | `record`, the space id, the record id |

Each part comes with its length, so parts cannot slide into each other. A record moved to another id or another space,
a space key given for another space, or any byte changed, does not open.

## Records

- The data of a record is prefixed with its length and padded with zeros to 256 bytes, then powers of two up to 16 KiB,
  then whole multiples of 16 KiB. The server learns the size class, not the size.
- A record id is random, or, when the app's own id would tell something (the date of a diary day, a path), the
  HMAC-SHA256 of it under the id key of the space: every device finds the same id, the server cannot read it.

## Passphrase

- Argon2id, version 0x13, 32 bytes out. Default cost: 64 MiB of memory, 3 passes, 1 lane. The cost is written in the
  slot, so that it can be raised later.
- A slot that asks for less than 8 MiB or one pass, or more than 1 GiB, 10 passes or 4 lanes, is refused before any
  derivation: a server cannot make a device run out of memory, nor make a key cheap to guess.

## Recovery key

Crockford's base32 digits (no I, L, O, U), in groups of six. 52 digits carry the 256 bits; the last two check them, so
that a typing mistake is told apart from a wrong key in all but about one case in a thousand. Case, dashes and spaces
do not matter, and O is read as 0, I and L as 1.

## What this protects, and what it does not

- A server, its operator or whoever takes its database sees what [protocol.md](protocol.md) lists: accounts, spaces,
  how many records and when they change, their size classes. Not the content, the names or the ids of the apps' own
  elements.
- Changed, swapped or replayed values from another place are refused. A server can still give an **older** version of
  a record it once held, or leave a record out: the client keeps the last sequence it read and refuses one that goes
  back, but does not yet check the state as a whole. A record of the state, sealed by the devices, comes with the sync
  queue.
- Without the passphrase and the recovery key, and without a device that is still open, the data cannot be opened by
  anyone.
- Keys open on a device are as safe as that device. The apps keep the account key in the system's keychain.
