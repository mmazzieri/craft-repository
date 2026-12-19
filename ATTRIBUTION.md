# Attribution

## Provenance of the design

The protocol was written for this repository by Claude at the request of Mauro Mazzieri, from the needs of the Craft
apps (CashCraft, BalanceCraft, DiaryCraft, MusicCraft). It uses only public, general techniques: version numbers checked
on write, change feeds by sequence number, content addressed by SHA-256. No code, text or design document of any other
product was used.

## Third-party material

Rust crates are listed with their licenses by `cargo deny list`; `cargo deny check licenses` keeps them on the allowlist
in `deny.toml`. Direct dependencies:

| Crate | Version | License |
|---|---|---|
| serde, serde_json | 1 | MIT OR Apache-2.0 |
| base64 | 0.22 | MIT OR Apache-2.0 |
| sha2 | 0.11 | MIT OR Apache-2.0 |
| argon2 | 0.6 | MIT OR Apache-2.0 |
| chacha20poly1305 | 0.11 | Apache-2.0 OR MIT |
| hkdf, hmac | 0.13 | MIT OR Apache-2.0 |
| zeroize | 1 | Apache-2.0 OR MIT |
| getrandom | 0.4 | MIT OR Apache-2.0 |
| rusqlite | 0.44 | MIT (bundles SQLite, in the public domain) |
| postgres | 0.19 | MIT OR Apache-2.0 |
| tiny_http | 0.12 | MIT OR Apache-2.0 |
| ureq (tests only) | 3 | MIT OR Apache-2.0 |
