# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.12.26](https://github.com/cetanu/rtmp-manager/compare/v0.12.25...v0.12.26) - 2026-12-18

### Added

- *(targets)* collapse target cards by default and integrate OAuth status button

## [0.12.25](https://github.com/cetanu/rtmp-manager/compare/v0.12.24...v0.12.25) - 2026-12-18

### Added

- *(targets)* add target groups with group-level enable/disable

### Other

- formatting

## [0.12.24](https://github.com/cetanu/rtmp-manager/compare/v0.12.23...v0.12.24) - 2026-12-16

### Added

- persist webhook audit and application logs in sqlite

### Other

- formatting
- *(web)* make If-None-Match ETag scanner state explicit
- *(automations)* make CompiledRulesCache state explicit
- *(web)* make OverlayHub subscriber lifecycle explicit with SubscriberPhase
- *(automations)* make AlertQueue playback state explicit
- *(oauth)* make token validity states explicit with TokenValidity
- *(chat)* make YouTube web polling and gRPC session states explicit
- *(chat)* make Pomodoro and poll expiry timers explicit with ExpiryTimer
- *(chat)* make PollState lifecycle explicit with PollPhase
- *(server)* make relay run, direct test, and RTMP session outcomes explicit
- *(server)* make StreamActor preview, publish, and history states explicit

## [0.12.23](https://github.com/cetanu/rtmp-manager/compare/v0.12.22...v0.12.23) - 2026-12-11

### Fixed

- *(web)* key connected target loop in stream_info_panel

## [0.12.22](https://github.com/cetanu/rtmp-manager/compare/v0.12.21...v0.12.22) - 2026-12-11

### Fixed

- *(oauth)* infer redirect URI from request headers, encode scope spaces as %20, and preserve omitted chat fields on settings save

### Other

- *(config)* move validation onto structs via serde_valid and drop over-validation

## [0.12.21](https://github.com/cetanu/rtmp-manager/compare/v0.12.20...v0.12.21) - 2026-12-11

### Added

- *(targets)* add platform-specific targets, OAuth, and stream info management

## [0.12.20](https://github.com/cetanu/rtmp-manager/compare/v0.12.19...v0.12.20) - 2026-12-08

### Added

- *(events)* add a Rhai code editor with Vim mode

## [0.12.19](https://github.com/cetanu/rtmp-manager/compare/v0.12.18...v0.12.19) - 2026-12-07

### Fixed

- *(events)* preserve handler scroll and reconnect media library
- *(web)* refresh the open Variables panel after changes
- *(web)* build a startup buffer for the live preview
- *(web)* use Shaka Player for the HLS preview

### Other

- patch serde_json
- update default payload for testing webhook

## [0.12.18](https://github.com/cetanu/rtmp-manager/compare/v0.12.17...v0.12.18) - 2026-12-07

### Fixed

- add more buffer to HLS preview

## [0.12.17](https://github.com/cetanu/rtmp-manager/compare/v0.12.16...v0.12.17) - 2026-12-07

### Added

- *(web)* integrate the media library into Events
- *(web)* edit event handlers alongside the scripting reference
- *(web)* add visual media picker to handler editor

### Other

- formatting

## [0.12.16](https://github.com/cetanu/rtmp-manager/compare/v0.12.15...v0.12.16) - 2026-12-06

### Fixed

- *(deploy)* replace curl with urllib and accept 401 readiness check
- *(web)* keep the WebSocket open across navigation

## [0.12.15](https://github.com/cetanu/rtmp-manager/compare/v0.12.14...v0.12.15) - 2026-12-06

### Added

- memory is viewable on events page
- add scripting ref to events page
- notifications for more things + its own page
- *(media)* remove file capacity limit and refine upload header
- WIP: notifications for multiple thingies

### Fixed

- fill the viewport on the Logs page

### Other

- formatting
- offload backup passphrase PBKDF2 work to the blocking pool
- build target bitrate series in one pass per metrics update
- stream HLS preview segments with bounded response buffering
- load webhook audit payload details on demand when inspected
- update live log viewer incrementally and coalesce bursts
- load and refresh automation memory inspector only when open and relevant
- *(alerts)* serve conditional alert media requests from stored ETag metadata
- restrict alert metadata queries to referenced media
- reuse compiled automation matchers, scripts, and Rhai engine across events
- *(chat)* expire spam window keys incrementally in insertion order
- *(overlay)* stream incremental chat appends via shared overlay hub
- *(srt)* reject connections promptly before handshake when FFmpeg slots are full
- release SRT bridge resources when FFmpeg closes stdin
- bound preview restarts when FFmpeg repeatedly exits
- bound shutdown time across relay targets
- bound chat seen ID retention maintenance
- add perf tasks to look into
- add benchmark skeleton
- formatting
- misc, see body
- combine automations and notifications into events page
- font adjustments and consistency

## [0.12.14](https://github.com/cetanu/rtmp-manager/compare/v0.12.13...v0.12.14) - 2026-12-04

### Fixed

- remove mixpanel-rs because vuln

### Other

- update Cargo.lock dependencies
- use mixpanel sdk

## [0.12.13](https://github.com/cetanu/rtmp-manager/compare/v0.12.12...v0.12.13) - 2026-12-04

### Added

- cut back on telemetry, focus on what will help dev

### Fixed

- show actual error for failed procedure
- hardcode posthog public api key
- *(kick)* decode webhook public key response

### Other

- clippy lints
- formatting
- move telemetry to its own panel

## [0.12.12](https://github.com/cetanu/rtmp-manager/compare/v0.12.11...v0.12.12) - 2026-12-04

### Added

- *(telemetry)* flush on shutdown and default PostHog key in release builds

## [0.12.11](https://github.com/cetanu/rtmp-manager/compare/v0.12.10...v0.12.11) - 2026-12-03

### Added

- *(web)* improve alert media controls
- editor for positioning media

### Fixed

- *(ci)* restore release binary execute permissions
- remove hardcoded kick pubkey
- *(logging)* ensure subprocess and crate logs appear on logs page
- ffmpeg segfault

### Other

- speed up release validation
- *(core)* avoid network in Kick signature test
- formatting
- webhook audit styling

## [0.12.10](https://github.com/cetanu/rtmp-manager/compare/v0.12.9...v0.12.10) - 2026-12-03

### Fixed

- crash when finding ffmpeg binary

## [0.12.9](https://github.com/cetanu/rtmp-manager/compare/v0.12.8...v0.12.9) - 2026-12-03

### Fixed

- *(chat)* persist message size controls
- *(chat)* improve acknowledge responsiveness

### Other

- download static ffmpeg binary instead of extracting

## [0.12.8](https://github.com/cetanu/rtmp-manager/compare/v0.12.7...v0.12.8) - 2026-12-03

### Added

- *(web)* log and audit all incoming webhook requests

### Fixed

- *(release)* track workspace crates in release-plz without duplicate releases
- *(web)* emit snake_case StreamState in data-preview-state for HLS preview
- *(web)* keep current view when starting a test stream

## [0.12.7](https://github.com/cetanu/rtmp-manager/compare/v0.12.6...v0.12.7) - 2026-11-30

### Fixed

- *(release)* include workspace crate diffs in git-only release-plz checks

## [0.12.6](https://github.com/cetanu/rtmp-manager/compare/v0.12.5...v0.12.6) - 2026-11-30

### Added

- automations can target webhooks

### Fixed

- update age and simplify automation save

### Other

- format chat_automations and ignore transitive age advisories

## [0.12.5](https://github.com/cetanu/rtmp-manager/compare/v0.12.4...v0.12.5) - 2026-11-24

### Fixed

- disallow overwriting the backup passphrase without supplying the old one

### Other

- formatting
- update cookie dependency
- add screenshots

## [0.12.4](https://github.com/cetanu/rtmp-manager/compare/v0.12.3...v0.12.4) - 2026-11-22

### Added

- incr/decr of chat font size
- replace focus timer with an hourglass lol :)

### Other

- update deps

## [0.12.3](https://github.com/cetanu/rtmp-manager/compare/v0.12.2...v0.12.3) - 2026-11-19

### Added

- *(backup)* add age-encrypted configuration export with secrets

### Fixed

- *(deps)* downgrade age to 0.11.5 to resolve RUSTSEC-2026-0387
- *(deploy)* initialize fresh database and verify application health

### Other

- dont run long tests unless lints pass
- fmt
- *(alerts)* revalidate alert media with ETag instead of fixed max-age
- *(web)* redesign settings into tabbed panels with clearable secret fields
- *(web)* soften active navigation link highlight
- *(web)* improve chat poll setup and footer responsive layout
- *(alerts)* cache alert media privately for one hour
- remove host deployment section from README
- *(deploy)* replace Salt with shared Python runner

## [0.12.2](https://github.com/cetanu/rtmp-manager/compare/v0.12.1...v0.12.2) - 2026-11-13

### Fixed

- *(overlay)* center alert positioning coordinates

### Other

- update deps
- fix workspace versioning
- add license

## [0.12.1](https://github.com/cetanu/rtmp-manager/compare/v0.12.0...v0.12.1) - 2026-11-13

### Added

- *(automations)* centralize alert queue and repeat controls
- dedupe chat messages
- overlay takes up entire canvas, media can be positioned

### Fixed

- *(overlay)* align positioned alerts to their origin
- *(chat)* persist repeated message window
- *(release)* scope git_only and tag template to rtmp-proxy

### Other

- stabilize chat layout and prune trivial checks
- formatting
- *(automations)* own draft testing and previews
- *(release)* configure release-plz for single binary release
- split backend and dashboard into workspace crates

## [0.12.0](https://github.com/cetanu/rtmp-manager/compare/v0.11.0...v0.12.0) - 2026-11-11

### Added

- *(deps)* upgrade topcoat to 0.12

### Fixed

- vulns and lints

### Other

- *(web)* allow countdown to cross a second boundary
- *(web)* use topcoat page metadata

## [0.11.0](https://github.com/cetanu/rtmp-manager/compare/v0.10.1...v0.11.0) - 2026-11-03

### Added

- support mp4 videos in automation overlays

### Other

- formatting

## [0.10.1](https://github.com/cetanu/rtmp-manager/compare/v0.10.0...v0.10.1) - 2026-11-02

### Added

- *(ui)* confirm deletions with a shared button
- *(automations)* prefill an example script

### Fixed

- *(overlay)* constrain and center alert text
- report visible inline errors consistently

### Other

- formatting
- *(media)* simplify library copy

## [0.10.0](https://github.com/cetanu/rtmp-manager/compare/v0.9.1...v0.10.0) - 2026-11-01

### Added

- add chat automations and alerts
- improve target controls

### Other

- formatting

## [0.9.1](https://github.com/cetanu/rtmp-manager/compare/v0.9.0...v0.9.1) - 2026-10-25

### Added

- *(webhooks)* show localized timestamps and payload popover in audit log
- *(logs)* display compact HH:MM:SS.mmm timestamps
- *(util)* add localized and compact timestamp formatters
- *(ui)* add floating and popover components from topcoat registry

### Fixed

- *(deps)* bump rustls, webpki, tokio and crypto crates for security advisories
- *(metrics)* stream events via fetch and mount once children render
- *(chat)* associate poll form labels with their controls

### Other

- *(web)* apply topcoat fmt to navigation and webhook audit components
- *(goals)* plan passkey-based authentication for GOAL-202
- *(targets)* generate form control ids with element_id
- *(nav)* render navigation links from a static item table
- *(deps)* upgrade topcoat to 0.11 and pin rust toolchain to 1.99
- ignore sqlite journal files

## [0.9.0](https://github.com/cetanu/rtmp-manager/compare/v0.8.0...v0.9.0) - 2026-10-09

### Fixed

- *(overlay)* keep chat scrolled to the latest message
- *(chat)* keep focus controls in sync with inbox state

## [0.8.0](https://github.com/cetanu/rtmp-manager/compare/v0.7.0...v0.8.0) - 2026-10-06

### Added

- *(chat)* rename queue toggle and separate ingestion controls
- *(chat)* move queue mode to the inbox toggle row

### Fixed

- *(chat)* react to queue mode changes in inbox action buttons
- *(chat)* highlight the first message only in queue mode
- *(salt)* extract archives and restart RTMP only on updates

## [0.7.0](https://github.com/cetanu/rtmp-manager/compare/v0.6.0...v0.7.0) - 2026-10-05

### Added

- *(web)* replace custom navigation with Topcoat links
- *(web)* stream live panels through connected Topcoat shards
- *(metrics)* split data transfer charts
- *(chat)* make inbox queue mode configurable

### Fixed

- *(web)* restore global connection status with WebSocket heartbeats
- *(chat)* restore inbox viewport height after native navigation
- *(targets)* key repeated controls to prevent ambiguous identities

### Other

- remove unused UI code and local test scripts
- *(logs)* remove redundant panel connection status
- *(chat)* cover viewport filling and scrolling in Chromium
- *(web)* use Topcoat signals for password visibility
- *(dev)* add Topcoat development and formatting commands
- *(deps)* upgrade Topcoat to 0.10 and require Rust 1.98
- clean up goals.md
- add git hooks

## [0.6.0](https://github.com/cetanu/rtmp-manager/compare/v0.5.0...v0.6.0) - 2026-09-26

### Added

- *(config)* [**breaking**] make SQLite the only disk config store
- *(web)* show control link connection status

### Fixed

- *(web)* update preview bitrate from metrics events

### Other

- *(web)* refine dashboard labels and controls
- *(chat)* expand inbox and refresh controls

## [0.5.0](https://github.com/cetanu/rtmp-manager/compare/v0.4.0...v0.5.0) - 2026-09-24

### Added

- *(metrics)* track and chart cumulative data transferred
- *(metrics)* give targets their own section below stream ingest

### Fixed

- *(webhooks)* truncate audit payload rendering to 2K chars
- *(web)* stop sending spurious chat_changed on SSE connect
- *(web)* add body limits to acknowledge, poll-clear and test-stream routes
- *(security)* stop rendering secret values into settings forms
- *(auth)* accept bearer overlay tokens and guard API against CSRF
- *(stream)* preview restart circuit breaker and cached playlist state
- *(srt)* bound bridge resources and account ingest bytes
- *(relay)* bound waits, release ffmpeg slots, calm reconnects
- *(rtmp)* tear down abrupt disconnects and reject non-live apps
- *(notifications)* harden Discord webhook delivery and formatting
- *(metrics)* fall back to wall-clock time when system time is unavailable
- *(logs)* redact URLs in SSE log viewer entries
- *(config)* restore redacted stream keys matched by target identity
- *(security)* always enforce 0600 permissions on the config database
- *(chat)* tolerate poll disappearing while recording a vote
- *(chat)* keep poll button in place when focus mode starts

### Other

- formatting
- *(web)* reskin dashboard as control-room HUD
- *(chat)* reuse compiled YouTube URL regexes

## [0.4.0](https://github.com/cetanu/rtmp-manager/compare/v0.3.20...v0.4.0) - 2026-09-23

### Added

- poll/voting

## [0.3.20](https://github.com/cetanu/rtmp-manager/compare/v0.3.19...v0.3.20) - 2026-09-21

### Added

- *(overlay)* full-window focus banner, waiting count and opacity control
- *(chat)* make inbox fill viewport and move toggles to toolbar card
- *(chat)* persist pomodoro focus mode across restarts
- *(cli)* add project-local migrate binary
- *(db)* apply embedded toasty migrations on startup
- *(metrics)* add chat messages chart
- emoji support for chat

### Fixed

- *(db)* keep raw migration error out of info logs
- *(clippy)* implement Default for WebhookAudit
- *(preview)* recover stalled HLS playback

### Other

- document inactive rsa advisory
- formatting
- remove redundant comments and tests
- extract shared library target
- *(deps)* bump toasty from 0.9 to 0.10

## [0.3.19](https://github.com/cetanu/rtmp-manager/compare/v0.3.18...v0.3.19) - 2026-09-20

### Fixed

- *(runtime)* handle ingest and logging failures gracefully
- *(relay)* bound test stream resources
- *(config)* redact secrets from exports
- *(web)* bound request body sizes
- *(security)* block SSRF destinations
- *(webhook)* reject oversized and replayed events
- *(security)* scope OBS overlay access
- *(metrics)* calculate bitrate over elapsed time

### Other

- *(chat)* decouple YouTube worker from ChatHandle
- *(config)* split configuration merge and validation
- *(kick)* cover future webhook timestamps
- *(server)* back off idle stream polling
- *(config)* cache exported JSON
- *(server)* use async preview filesystem operations
- *(concurrency)* use non-poisoning locks
- *(chat)* bound inbox queries and batch deletes

## [0.3.18](https://github.com/cetanu/rtmp-manager/compare/v0.3.17...v0.3.18) - 2026-09-20

### Fixed

- use toggle for youtube polling state
- *(logging)* preserve context when redacting URLs
- *(overlay)* validate and bound query parameters
- *(logging)* avoid initialization panic and record typed fields
- *(config)* make form updates explicit and preserve target secrets

### Other

- clippy lints
- deduplicate chat rendering and webhook dispatch
- *(youtube)* narrow parser helper visibility
- *(kick)* centralize API request handling
- *(config)* share chat flag updates
- *(chat)* centralize actor command calls
- *(metrics)* retain history by time window
- *(web)* share chat source rendering helpers
- *(chat)* centralize shared ingest state
- *(chat)* decouple webhook events from server state
- *(web)* apply component formatting
- *(chat)* harden chat ingestion and use typed states

## [0.3.17](https://github.com/cetanu/rtmp-manager/compare/v0.3.16...v0.3.17) - 2026-09-19

### Added

- *(server)* add SRT ingest

## [0.3.16](https://github.com/cetanu/rtmp-manager/compare/v0.3.15...v0.3.16) - 2026-09-18

### Other

- test and reuse release artifacts

## [0.3.15](https://github.com/cetanu/rtmp-manager/compare/v0.3.14...v0.3.15) - 2026-09-18

### Fixed

- *(ci)* specify repository for release upload

## [0.3.14](https://github.com/cetanu/rtmp-manager/compare/v0.3.13...v0.3.14) - 2026-09-18

### Fixed

- *(ci)* build release against target glibc

## [0.3.13](https://github.com/cetanu/rtmp-manager/compare/v0.3.12...v0.3.13) - 2026-09-18

### Fixed

- *(deploy)* stop service before extracting release

## [0.3.12](https://github.com/cetanu/rtmp-manager/compare/v0.3.11...v0.3.12) - 2026-09-18

### Fixed

- *(ci)* stage bundled release assets explicitly

## [0.3.11](https://github.com/cetanu/rtmp-manager/compare/v0.3.10...v0.3.11) - 2026-09-18

### Added

- *(chat)* add test message endpoint

### Fixed

- *(tests)* bundle assets from test binary
- *(tests)* load assets from profile directory
- *(chat)* remove numbers from sample usernames

### Other

- clippy lints
- turn kick K into an svg
- test chat message formatting/change
- normalize chat source formatting
- *(topcoat)* bundle assets with release artifacts

## [0.3.10](https://github.com/cetanu/rtmp-manager/compare/v0.3.9...v0.3.10) - 2026-09-18

### Added

- *(dev)* add local dashboard and test stream automation scripts
- *(web)* add favicon embedded asset and link
- *(web)* add form POST endpoint for running test streams

### Fixed

- *(relay)* add process timeout to direct test streams

### Other

- *(assets)* avoid asserting exact count in startup assets test
- *(assets)* update expected embedded asset count and assertions
- add logo to README
- add integration test job with MediaMTX service container

## [0.3.9](https://github.com/cetanu/rtmp-manager/compare/v0.3.8...v0.3.9) - 2026-09-18

### Added

- *(stream)* stream logs and track outbound metrics during test streams

### Other

- *(relay)* replace slow test stream test with unit tests

## [0.3.8](https://github.com/cetanu/rtmp-manager/compare/v0.3.7...v0.3.8) - 2026-09-17

### Added

- *(chat)* add OBS browser source overlay

### Other

- *(deps)* upgrade topcoat to 0.8
- bump dependencies
- formatting

## [0.3.7](https://github.com/cetanu/rtmp-manager/compare/v0.3.6...v0.3.7) - 2026-09-04

### Added

- *(metrics)* stream dashboard updates over SSE
- *(webhooks)* add troubleshooting audit

## [0.3.6](https://github.com/cetanu/rtmp-manager/compare/v0.3.5...v0.3.6) - 2026-08-31

### Added

- *(chat)* style Kick messages in green
- *(kick)* resolve channels by slug

### Other

- *(config)* update encrypted pillar

## [0.3.5](https://github.com/cetanu/rtmp-manager/compare/v0.3.4...v0.3.5) - 2026-08-31

### Added

- *(kick)* manage chat webhook subscriptions

### Fixed

- *(ui)* label webhook controls accurately

### Other

- add product engineering roadmap
- *(kick)* add webhook settings to example

## [0.3.4](https://github.com/cetanu/rtmp-manager/compare/v0.3.3...v0.3.4) - 2026-08-31

### Added

- *(logging)* log webhook activity

## [0.3.3](https://github.com/cetanu/rtmp-manager/compare/v0.3.2...v0.3.3) - 2026-08-31

### Added

- *(chat)* ingest X broadcast webhooks
- *(chat)* add Kick chat toggle
- *(webhooks)* broadcast inbound events
- *(ui)* display version in navigation

### Fixed

- *(ci)* configure release-plz for git-only releases
- *(security)* replace vulnerable RSA verifier
- *(ci)* specify release repository

### Other

- *(chat)* remove external ingest endpoint

## [0.3.2](https://github.com/cetanu/rtmp-manager/releases/tag/v0.3.2) - 2026-08-30

### Added

- rework YouTube chat polling

### Fixed

- *(deps)* update h2 security patch
- *(ci)* run cargo audit without lock flag
- fix chat polling toggle buttons
- fix publishing/hls preview
- fix test stream button
- fix caddy config
- fix paths

### Other

- align package version with release tag
- automate releases with release-plz
- more refactor. destruction of the shitty arc mutex spam
- refactor
- remove "empty_state" box
- bump
- the great deslopification
- Release v0.1.19
- Redesign chat inbox queue
- remove caddy
- support X live chat
- Add YouTube chat polling toggle
- tokio toasty and serde valid instead of raw sqlite
- lints and cleanup
- better diagnostics from ffmpeg errors
- hide keys from logs, test streams bypass publish lifecycle
- update config
- lints
- allow viewing and editing secrets but hide by default
- metrics page with charts
- add logs page
- split up salt states
- split up web app into pages
- manage ffmpeg install
- optimize binary size
- add websockets for chat and preview
- upgrade toolchain
- lock down the stream key
- add stream preview before publishing to targets
- ensure bundle assets are included and installed
- add environment pillar dummy
- trigger deployments after release upload
- add json config
- add encrypted Git pillar contract
- initial rtmp-manager application
