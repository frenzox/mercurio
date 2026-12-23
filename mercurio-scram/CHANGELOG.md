# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0](https://github.com/frenzox/mercurio/compare/mercurio-scram-v0.3.0...mercurio-scram-v0.4.0) - 2026-12-23

### Added

- *(core,packets,scram,storage)* add standard traits and non_exhaustive markers

## [0.3.0](https://github.com/frenzox/mercurio/compare/mercurio-scram-v0.2.1...mercurio-scram-v0.3.0) - 2026-12-22

### Fixed

- *(scram)* cap PBKDF2 iterations, zeroize secrets, add y,, binding, and tighten ABNF

### Other

- format workspace with rustfmt

## [0.2.1](https://github.com/frenzox/mercurio/compare/mercurio-scram-v0.2.0...mercurio-scram-v0.2.1) - 2026-11-30

### Other

- describe SCRAM channel binding in the READMEs

## [0.2.0](https://github.com/frenzox/mercurio/compare/mercurio-scram-v0.1.0...mercurio-scram-v0.2.0) - 2026-11-11

### Added

- *(scram)* [**breaking**] bind exchanges to the TLS channel with tls-exporter

### Fixed

- *(mercuriod)* key SCRAM credentials by the prepared user name
- *(scram)* [**breaking**] prepare user names with SASLprep

### Other

- *(scram)* fix stale comments and test order
- release

## [0.1.0](https://github.com/frenzox/mercurio/releases/tag/mercurio-scram-v0.1.0) - 2026-11-11

### Added

- *(scram)* add a shared SCRAM-SHA-256 crate

### Other

- *(server)* drop rand for getrandom and std's RandomState
- share one lint configuration across the workspace
- inherit shared package metadata from [workspace.package]
- declare shared third-party dependencies once for the workspace
