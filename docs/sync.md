# Sync

`craft_repository_client::sync` keeps a device in step with a space. The app keeps its own data as it always did
(SQLite, a JSON file, a folder) and gives the round two things: a `SyncState`, saved with its data, and a `Replica`,
its way of taking a record and of settling a conflict.

## A round

1. **Read.** Every record changed since the last sequence the device read, all pages.
2. **Check.** The last state record among them must describe exactly the records the device now knows (below). If it
   does not, the round stops with `Tampered` and **nothing is given to the app**.
3. **Give to the app.** A record that changed only on the server goes to `Replica::apply`. A record that changed on
   both sides goes to `Replica::resolve`, which answers `Mine` (send the local change over the server's), `Theirs`
   (drop the local change and take the server's) or `Merged` (send this instead). The rule is the app's: per field for
   BalanceCraft, the whole transaction for CashCraft, both texts kept for DiaryCraft.
4. **Send.** The queued changes, each from the version the device knows, in commits within the server's limits, each
   with a new state record. A conflict sends the round back to step 1; after eight rounds of other devices writing in
   between, it gives up and says so.

A deletion of something the server never had is dropped from the queue, not sent.

## The state record

A record with an opaque id of its own, sealed like the others, rewritten by every commit. It holds a generation that
only grows, the number of live records and a SHA-256 digest of every live record's id and content, as they will be
once the commit is applied.

- Every commit rewrites it from the version the device read, so a commit from a device that has not read the latest
  changes is refused: commits to a space happen one after the other, each from a device that knew everything before it.
- A device that has read up to the end compares the digest with what it knows. A server that leaves a record out,
  gives an older version of one, or brings back a deleted one, is caught there.
- A generation lower than one the device already saw is refused.

## What it does not catch

A server can show a device the space as it was some time ago, whole and consistent, as long as that device has not
read past it: a device that last read at sequence 40 cannot tell a server that stops at 45 from one that has nothing
after 45. Two devices that compare their last generations (a later feature) would. Within one device, the sequence and
the generation never go back.

## Keeping the state

`SyncState` is serde: the app saves it with its own data, in the same transaction, so that a crash leaves both from
the same moment. It holds the last sequence read, the version and content digest of every record known, the queue of
changes not sent, and the last generation.
