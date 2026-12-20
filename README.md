# craft-repository

A server that keeps the data of the Craft apps for their users without being able to read it. The apps encrypt every
record on the device, with keys that only the user holds; the server stores the encrypted records in a database,
orders the changes and keeps several devices in step.

Anyone can run their own server, or use a hosted one: every server speaks the same open protocol and passes the same
conformance suite, so moving from one to another is a matter of changing an address.

- [docs/protocol.md](docs/protocol.md): the protocol, version 1.
- [docs/encryption.md](docs/encryption.md): keys, slots and sealing of records.
- [docs/sync.md](docs/sync.md): the sync round and the state record.
- [docs/server.md](docs/server.md): running the server on SQLite or PostgreSQL.
- [docs/plan.md](docs/plan.md) (Italian): decisions and steps.

Status: the protocol and its conformance suite; the client library with keys, slots, sealing, a session and the sync
round; the server, on SQLite or PostgreSQL, which passes the suite over HTTP. The apps come next, CashCraft first.

## Building

`cargo xtask ci` (fmt, clippy with `-D warnings`, tests), `cargo deny check licenses bans sources`.

## License

MIT OR Apache-2.0, at your option. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
