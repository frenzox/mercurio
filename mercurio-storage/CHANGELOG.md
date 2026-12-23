# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.3](https://github.com/frenzox/mercurio/compare/mercurio-storage-v0.4.2...mercurio-storage-v0.4.3) - 2026-12-23

### Added

- *(core,packets,scram,storage)* add standard traits and non_exhaustive markers

### Fixed

- *(storage)* pin Postgres migration test indices to explicit constants
- *(server,storage,daemon)* harden auth timing, HTTP openat, quotas, storage perms, dynsec, and Unix sockets
- *(server,storage,daemon)* enforce max_keepalive on MQTT 3.x, fail closed on expired CRLs, persist retain mount_point, warn on plaintext bridge auth

## [0.4.2](https://github.com/frenzox/mercurio/compare/mercurio-storage-v0.4.1...mercurio-storage-v0.4.2) - 2026-12-22

### Fixed

- *(storage)* enable tracing under the sqlite feature
- *(storage)* fix SQLite cursor index seeks, async gate, and MemoryStore load_clients
- *(storage)* encode properties eagerly, fence before migrate, and harden postgres store

### Other

- *(deps)* bump the cargo group and adapt to the new APIs
- format workspace with rustfmt

## [0.4.1](https://github.com/frenzox/mercurio/compare/mercurio-storage-v0.4.0...mercurio-storage-v0.4.1) - 2026-11-30

### Other

- *(deps)* bump the cargo group and adapt to the new APIs

## [0.4.0](https://github.com/frenzox/mercurio/compare/mercurio-storage-v0.3.3...mercurio-storage-v0.4.0) - 2026-11-11

### Added

- *(server)* [**breaking**] start brokers through Server::builder
- *(server)* [**breaking**] hand a departed share member's messages to its group
- *(storage)* [**breaking**] key stored client state by mount point and client id
- *(core)* [**breaking**] make encoding fallible and refuse what peers must reject
- *(storage)* [**breaking**] make the PostgreSQL pool size and wait configurable
- *(storage)* [**breaking**] tell fenced and transient storage failures apart

### Fixed

- *(storage)* fail every undecodable stored value the same way
- *(storage)* version the SQLite schema and keep one broker per database
- *(server)* [**breaking**] keep the queues of connected persistent sessions in storage
- *(storage)* [**breaking**] store subscription changes one at a time
- *(server)* [**breaking**] keep incoming QoS 2 state and record it only once accepted
- *(storage)* [**breaking**] keep RETAIN and the expiry deadline of in-flight messages
- *(storage)* keep a PostgreSQL standby waiting and its schema hands off
- *(storage)* [**breaking**] require TLS for remote PostgreSQL and when a CA is set
- *(storage)* open SQLite databases in WAL mode
- *(storage)* roll back the SQLite transaction when COMMIT fails

### Other

- Merge branch 'feat/mount-point-client-ids'
- share one lint configuration across the workspace
- inherit shared package metadata from [workspace.package]
- declare shared third-party dependencies once for the workspace
- depend on webpki-roots 1 in the client and storage
- Merge branch 'master' into refactor/codec-api
- *(storage)* [**breaking**] restore stored sessions in pages with one query per table
- *(storage)* [**breaking**] look retained messages up by topic range, a page at a time
- *(core)* [**breaking**] replace QoS and RetainHandling Invalid with TryFrom
- *(storage)* [**breaking**] make apply the only write and share one conformance suite

## [0.3.3](https://github.com/frenzox/mercurio/compare/mercurio-storage-v0.3.2...mercurio-storage-v0.3.3) - 2026-11-10

### Added

- *(storage)* keep broker bans in PostgreSQL
- *(storage)* keep broker bans in the memory and SQLite stores
- *(server)* split starting the broker from running it, with an Admin handle

## [0.3.2](https://github.com/frenzox/mercurio/compare/mercurio-storage-v0.3.1...mercurio-storage-v0.3.2) - 2026-11-09

### Other

- *(storage)* document the SQLite and PostgreSQL backends on docs.rs

## [0.3.1](https://github.com/frenzox/mercurio/compare/mercurio-storage-v0.3.0...mercurio-storage-v0.3.1) - 2026-11-09

### Fixed

- *(storage)* bump rusqlite to pick up the patched bundled SQLite

## [0.3.0](https://github.com/frenzox/mercurio/compare/mercurio-storage-v0.2.0...mercurio-storage-v0.3.0) - 2026-11-08

### Fixed

- *(server)* resume a session only for the user and listener it belongs to

### Other

- [**breaking**] remove API the crates never used
- *(storage)* point stores overriding apply to apply_each
- declare Rust 1.89 as the minimum supported version
- *(storage)* [**breaking**] keep database libraries' types out of the API

## [0.2.0](https://github.com/frenzox/mercurio/compare/mercurio-storage-v0.1.0...mercurio-storage-v0.2.0) - 2026-11-08

### Added

- *(storage)* [**breaking**] apply changes in batches, fenced on PostgreSQL
- *(storage)* add a PostgreSQL backend

### Fixed

- [**breaking**] drop the std feature from crates that always need std
- *(storage)* build the postgres feature without tokio's macros

### Other

- document storage durability, failover timings and PgBouncer
- *(storage)* share column encodings between SQL backends
- add a changelog to every crate

## [0.1.0](https://github.com/frenzox/mercurio/releases/tag/mercurio-storage-v0.1.0) - 2026-11-08

### Added

- stop sending retained messages whose publisher lost access
- publish mosquitto's traffic, load and client statistics in $SYS
- *(storage)* add a store for messages queued for offline clients
- *(server)* run on any storage backend, expiring sessions across restarts
- support MQTT 5 subscription identifiers
- support MQTT 5 subscription options
- honour the MQTT 5 Message Expiry Interval
- forward MQTT 5 message properties to subscribers
- *(core,packets)* add no_std support for embedded systems
- *(storage)* add SQLite persistent storage backend
- *(storage)* add storage abstraction layer

### Fixed

- *(server)* deliver one copy to clients with overlapping subscriptions
- *(storage)* report unreadable message properties instead of dropping them
- *(storage)* remove expired retained messages instead of skipping them
- keep will messages accurate across reconnects and restarts
- *(server)* resend unacknowledged messages when a session resumes
- don't match $-prefixed topics with leading wildcards
- *(server)* persist the granted QoS of each subscription

### Other

- link to the documentation on GitHub Pages
- give every crate a README for its crates.io page
- add the metadata crates.io needs to publish each crate
- dual-license under MIT or Apache-2.0
