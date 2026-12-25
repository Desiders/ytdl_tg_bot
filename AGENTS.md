# ytdl_tg_bot Workspace Guide

## Purpose

This workspace contains a Telegram bot, a shared downloader-client crate, a gRPC downloader service, a separate cookie-assignment controller, and the database migration crate.

- `bot`: accepts Telegram updates, enqueues download jobs into a durable Valkey/Redis stream, runs a dynamic dispatcher that drains that queue, caches Telegram `file_id`s in PostgreSQL, routes downloads to downloader nodes, and uploads media to Telegram
- `downloader_client`: shared downloader-node discovery, mTLS client setup, routing, downloader failover, and RPC adapters for every downloader-node service
- `downloader`: runs `yt-dlp` and `gallery-dl`, resolves DRM music links through `spotdl`, resolves Instagram/Facebook links through snapsave, recognizes songs through `SongRec`, fetches and embeds thumbnails, and streams results back over gRPC
- `cookie_assignment`: discovers downloader nodes and pushes cookie files to them over gRPC
- `migration`: SeaORM migrations for the bot database; also used by bot tests to build a schema in a throwaway PostgreSQL container
- `proto`: shared protobuf definitions used by the runtime services

This file describes the current architecture and the rules future changes should follow. It is not an implementation plan.

## Workspace Layout

- root workspace members: `bot`, `cookie_assignment`, `downloader`, `downloader_client`, `migration`, `proto`
- helm charts:
  - `charts/infra`
  - `charts/bot`
  - `charts/cookie-assignment`
  - `charts/downloader`
- config templates (committed) and local configs (gitignored):
  - `configs/config.example.toml` -> `configs/config.toml`
  - `configs/cookie_assignment.example.toml` -> `configs/cookie_assignment.toml`
  - `configs/downloader.example.toml` -> `configs/downloader.toml`
- config path env vars: `CONFIG_PATH` (bot), `DOWNLOADER_CONFIG_PATH`, `COOKIE_ASSIGNMENT_CONFIG_PATH`
- `DOWNLOADER_SERVICE_DNS` (`host:port`) is required by the bot and the cookie-assignment controller; the charts set it to `downloader.<namespace>.svc.cluster.local:50051`
- Dockerfiles live in `deployment/` (`Dockerfile.<component>` for release, `Dockerfile.<component>.dev` for the local Compose stack)
- bot locales live in `bot/locales/`; add every new text key to all locale files
- `justfile` is the entry point for lint, fmt, images, Helm, and Kubernetes helpers

## Docker Compose Development

- `docker-compose.yaml` runs the bot with one downloader, cookie assignment, PostgreSQL, Valkey, the local Telegram Bot API with an nginx file server, yt-toolkit, and the PO-token provider.
- Compose uses the existing `deployment/Dockerfile.*.dev` files with `Cargo.lock` and `k8s-dev`. Build each package in its own Cargo invocation to keep database TLS features out of downloader/cookie-assignment binaries.
- Applications directly mount the existing TOMLs from `configs/`. PostgreSQL, Valkey, and migrations use matching development credentials in the compose file. The controller directly mounts the existing `cookies/<domain>/<cookie-id>.txt` inventory.
- `.env.example` contains local Telegram Bot API container credentials and optional PostgreSQL/Valkey host ports. Only the databases publish ports, bound to `127.0.0.1`; internal service ports are fixed. The bot token and application settings stay in TOML. Real `.env`, local TOMLs, cookies, and certificates are ignored.
- `just docker-compose-up` prepares persistent development mTLS certificates in the existing `tls/` directory with the `docker-compose-tls` recipe, then starts Compose in the foreground with all service logs; Ctrl+C stops the stack. Applications mount only their own identity and the CA certificate; the CA key is not mounted.
- Preserve DNS discovery and mTLS: the node service name and certificate SAN are both `downloader`.
- Only PostgreSQL and Valkey have Compose healthchecks. Migrations wait for PostgreSQL's TCP listener; the bot waits for successful migrations and Valkey readiness. Other dependencies use startup ordering. RustFS and cluster backup/operator infrastructure are not needed locally.
- See [Local Development](README.md#local-development) for startup instructions.

## Kubernetes Deployment & Infrastructure

The project is deployed to Kubernetes with separate Helm charts for:

- shared infrastructure (`charts/infra`): the internal CA `ClusterIssuer`
- bot runtime (`charts/bot`): bot Deployment, PostgreSQL (CloudNativePG), Valkey (`ValkeyCluster`), internal RustFS backup storage, PostgreSQL scheduled backup, local Telegram Bot API server with an nginx file server, yt-toolkit, and the migration Job template
- downloader nodes (`charts/downloader`): headless `downloader` Service, worker Deployment, and the shared `yt-pot-provider`
- cookie assignment (`charts/cookie-assignment`)

Cluster prerequisites: `cert-manager`, CloudNativePG `1.26+` (prefer `1.29+`), the Barman Cloud CNPG-I Plugin, and the Valkey operator. Install the infra chart before the app charts so `ca-issuer` exists before certificate resources are reconciled.

Versions to keep in sync when releasing a component: the crate `version` in `Cargo.toml`, `appVersion` in the chart `Chart.yaml`, and the image tag in the chart `values.yaml`.

### PostgreSQL Backup

The bot chart uses the current CloudNativePG plugin-based backup path.

- `charts/bot` creates a `barmancloud.cnpg.io/v1` `ObjectStore`.
- The `postgresql.cnpg.io/v1` `Cluster` references that object store through `spec.plugins`.
- `ScheduledBackup` uses `method: plugin` with `barman-cloud.cloudnative-pg.io`.
- Do not reintroduce `Cluster.spec.backup.barmanObjectStore`; that is the deprecated in-tree Barman Cloud path.
- CNPG backup schedules use six-field cron syntax with seconds first, for example `0 0 3 * * *`.
- The default chart includes single-node RustFS and bootstraps the `backups` bucket through a Helm hook Job.
- If RustFS is disabled and an external S3-compatible store is used, the bucket must exist before backups run.

### Valkey Queue

- `charts/bot` creates a `valkey.io/v1alpha1` `ValkeyCluster` named `valkey` with AOF persistence and `maxmemory-policy: noeviction`.
- Helm pins Valkey to `9.0.6` to avoid the cluster-mode AOF replay bug fixed in 9.0.2, which can restore acknowledged queue entries. Keep the Debian image variant for compatibility with Bash-based probes in older Valkey operators.
- The `admin` user password comes from the `valkey` Secret; bot config `[redis]` must use user `admin` and the same password.
- Valkey stores the durable queue, short-lived Telegram progress-throttle keys, expiring group-menu message IDs, and temporary format choices. Do not put caches that may be evicted into the same instance without changing the eviction policy.

### Local Telegram Bot API

- Helm and Compose pin the Telegram Bot API server image to `aiogram/telegram-bot-api:10.5`.
- The bot talks to a self-hosted `telegram-bot-api` in `--local` mode. In local mode `getFile` returns an absolute path and the server does not serve files over HTTP.
- The chart runs an nginx file server sidecar exposing the bot API work dir, and the bot downloads files from `[telegram_bot_api].file_server_url` by stripping `[telegram_bot_api].work_dir` from the path, then deletes the file over WebDAV `DELETE`.
- Omit `file_server_url` and `work_dir` when pointing the bot at the cloud API.

### Service Discovery (Dynamic Nodes)

The bot and the cookie-assignment controller do **not** use hardcoded node IPs or static node lists.

- Downloader nodes are discovered dynamically via Kubernetes Headless Service DNS.
- Clients resolve the `DOWNLOADER_SERVICE_DNS` authority, `downloader.<namespace>.svc.cluster.local:50051` in the charts.
- The lookup returns active pod IPs.
- The bot passes resolved endpoints into `NodeRouter`.
- The cookie-assignment controller uses the same DNS name for assignment cycles.

### Mutual TLS (mTLS) Constraints

All internal service-to-node communication uses strict mTLS.

- Certificates are issued by `cert-manager` with the shared internal CA.
- The infra chart owns the shared `ca-issuer` resources.
- Certificates and keys are mounted into containers at hardcoded paths. If you change the paths, update code and Helm together.

**Bot TLS paths:**

- CA: `/app/tls/ca.crt`
- Cert: `/app/tls/bot.crt`
- Key: `/app/tls/bot.key`

**Cookie-assignment TLS paths:**

- CA: `/app/tls/ca.crt`
- Cert: `/app/tls/cookie-assignment.crt`
- Key: `/app/tls/cookie-assignment.key`

**Downloader TLS paths:**

- CA: `/app/tls/ca.crt`
- Cert: `/app/tls/node.crt`
- Key: `/app/tls/node.key`

**Critical TLS Rule (SNI / ServerName):**

Both the bot and the cookie-assignment controller connect to nodes by IP address, but the downloader certificate SAN contains the DNS name. The gRPC TLS client **MUST** set `server_name` / SNI to `downloader.<namespace>.svc.cluster.local`. `downloader_client` takes that name from the host part of `DOWNLOADER_SERVICE_DNS`.

If this rule is broken, the TLS handshake fails with certificate verification errors.

Client channels also use HTTP/2 keepalive (30s interval, 20s timeout, while idle) so a half-open node connection surfaces as a stream error instead of a hang. Keep that when touching `downloader_client/src/client.rs`.

## Current Runtime Roles

### Bot

- accepts Telegram updates through long polling
- cleans incoming URLs with `clear-urls` embedded rules plus `[tracking_params]` (`CleanUrlMiddleware`)
- filters links by `[blacklisted].domains`, per-chat excluded domains, and messages sent via the bot itself; `yv2t_bot=false`-style skip params apply only to quiet group auto-downloads
- sets an acknowledgment reaction for `[domains_with_reactions]` on receipt; the worker clears it when the job finishes
- enqueues every download (command, bare link, chosen inline result) as a `DownloadJob` into the Valkey stream
- runs one Redis dispatcher that starts concurrent download tasks using fresh downloader capacity/load samples
- fetches media metadata through downloader nodes, with a PostgreSQL `file_id` cache in front (`downloaded_media`)
- resolves Spotify links to DRM-free sources through the node `MusicResolver` before metadata lookup
- uses yt-toolkit for YouTube inline info and inline text search
- selects nodes through `NodeRouter`
- downloads media streams from downloader nodes and forwards media plus thumbnail streams to Telegram
- refreshes node status every 5 seconds and node cookie capabilities every `[download].capabilities_refresh_interval` seconds (0 disables)
- recognizes songs for `/shazam` by downloading the Telegram file and calling the node `SongRecognizer`, then enqueues the found track as an audio download; in private chats a voice, audio, video or video note without a command runs the same flow
- serves the locales defined in `bot/src/locale.rs`; `/lang` switches the user's preferred locale
- in private chats `/start`, `/help`, `/stats`, and `/lang` without an argument open an inline-button menu (main, settings, language, help pages, stats, excluded domains) that edits one message per button press. Groups also support the menu through `/start` and `/lang` without arguments. Group `/help` replies with plain text and group `/stats` shows the summary and 30-day chart publicly. A bare link still downloads, except while that user's add-domain prompt waits for a typed domain

### Bot Queue Rules

- Handlers never download. They inject `EnqueueCommandDownload` or `EnqueueInlineDownload` and return.
- `bot/src/services/queue.rs` owns `XADD`, `XREADGROUP`, `XAUTOCLAIM` for stale cleanup only, ownership-gated atomic ACK/delete, progress-driven idle refresh, and TTL done markers. There are no application attempt counters, replacement-entry retries, or dead-letter writes.
- Queue statistics use the configured group's `lag` and `pending` from `XINFO GROUPS`. If lag is unknown, count entries after `last-delivered-id` in bounded `XRANGE` batches. Retained acknowledged stream entries are not waiting work.
- Queue statistics have a two-second deadline, including reconnect waits; unavailable queue data must not block the rest of `/stats`.
- One dispatcher consumer owns many concurrent deliveries through a `JoinSet`. Each fresh status sample provides at most the advertised free-slot budget, additionally bounded by total healthy node capacity minus locally running tasks. Credits are spent once per sample; completion alone does not refill a stale sample. Waiting backlog remains in Redis. These are backpressure hints, not node reservations; the downloader semaphore decides admission.
- Success, known failure, caught interactor panic, and ambiguous RPC all finish the queue entry when the worker can ACK. Interactors retain their user-facing error handling. If no node can admit the request, the downloader client waits for a fresh status sample and reroutes before execution starts. An already-claimed job waiting for admission keeps its PEL entry alive and does not spend its media-execution deadline; this is distinct from media progress. Forced abort or process crash leaves an entry pending; `XAUTOCLAIM` later discards it without media execution. This intentionally prefers losing an in-progress job over automatically duplicating an expensive download.
- Each worker job owns its own `ExecutionOutcome`. Pass it explicitly through interactor inputs, downloader calls, and messenger requests. Clone the handle into streams that outlive the call so progress and uncertainty reach the same worker even after error conversion. Ambiguity stops local node/format fallback but does not schedule Redis re-execution.
- Each media item has a fixed 360-second execution deadline shared by format fallbacks, downloader streaming, and Telegram upload. Progress never extends it. Playlist items are prepared and uploaded sequentially: the next item starts only after the current upload and cache handling finish, so no prepared item spends its deadline queued behind another upload. A new playlist item gets a fresh deadline; waiting for node capacity does not spend it. Confirmed admission-rejection RPC latency is not compensated. `[timeouts].send_by_id` remains a separate 360-second absolute request limit.
- There is no fixed whole-playlist timeout. Actual work progress, confirmed pre-admission waiting, or intentional Telegram cooldown waiting may refresh PEL idle at most once per minute, atomically and only while the same consumer owns the entry. This also protects final error reporting after uncertain execution. It prevents stale cleanup of a live job; it does not extend a media deadline. Stale cleanup never re-executes. `claim_min_idle_ms` covers the media limit, refresh interval, and cleanup slack: 540,000 ms by default. Redis does not atomically fence remote gRPC admission.
- Done markers suppress duplicate handling of a job ID, best-effort, for 24 hours by default. Abandoned PEL entries are discarded rather than replayed. Telegram sends can still have ambiguous outcomes.
- Format fallbacks after a known-finished candidate failure share the same 360-second deadline for that media item; uncertain execution stops fallback.
- `DownloadJob` remains JSON and accepts previously queued payloads with obsolete fields. New fields must use `#[serde(default)]`.
- Resolve literal links in command, quote, then reply order. Use Telegram UTF-16 offsets for the selected link's spoiler. Capture presentation before URL cleaning and carry it through format selection and the queue in `DownloadJob.media_options`. Pass `MediaOptions` directly through interactor inputs and messenger requests to the Telegram adapter. Keep request data out of globals and task-local storage. Keep it independent of cached files. Only single videos use the playback offset, and an explicit crop overrides it.
- Shutdown stops Redis reading, drains owned tasks for up to 20 seconds, then aborts and joins the remainder. Unfinished entries remain pending for later cleanup, not execution; no job tasks are detached.
- The Statistics menu in private chats and groups shows the summary above a native Rich Message slideshow and the buttons below it. Range callbacks and Refresh update all slides in the existing message. The public group `/stats` reply shows the slideshow for the default period. If Telegram rejects the Rich Message, statistics fall back to the text summary. The statistics summary reports waiting and pending/unacknowledged delivery counts separately from node active/capacity.
- The downloads and new chats slides use rolling averages over up to seven completed UTC days. New chat trends use creation dates of records currently classified as private chats, groups or supergroups. The downloads slide counts current `downloaded_media` rows by creation date and shows the total and counts by media type. The domains slide ranks up to 20 domains for the selected completed UTC days. Replacing a cache entry can update its creation timestamp. Serving an existing cache entry adds no record.

### Bot Messenger Boundary

- Outbound messenger operations should go through `MessengerPort` (`bot/src/services/messenger.rs`).
- `TelegramMessenger` (`bot/src/services/messenger/telegram.rs`) is the adapter that owns Telegram API calls, retries, parse modes, inline answer wiring, and Telegram media send/edit method construction.
- Transient progress edits use atomic Redis `SET NX PX` throttle keys: one update per chat every 5 seconds, or per inline message every 15 seconds. Intermediate updates are skipped; final/error edits are not throttled this way. Redis failures skip optional progress updates. Downloader liveness is independent of Telegram presentation.
- Adapter requests share an in-process Telegram retry-after cooldown, including media sends and cleanup. Both structured retry-after responses and explicit text-form flood waits returned as Bad Request establish this cooldown. Requests are spaced after cooldown expiry; existing in-flight requests cannot be recalled. Consumed upload streams are never automatically replayed or saved for retry; an upload failure asks the user to resend manually after any indicated cooldown. Replayable text/file-ID requests still honor retry-after. Other bot processes and the direct-Bot exceptions below do not share this cooldown.
- Telegram sends can have ambiguous outcomes: a timeout or transport error can leave an accepted send unconfirmed. Abandoned queue deliveries are discarded rather than replayed.
- Stop taking download progress updates when the media becomes ready and await any edit already underway before reusing the message. Progress edits have a short request timeout and are never retried. Send the optional "Sending" status before a staged upload. A dropped or timed-out Telegram request can still be applied remotely. Fatal download errors join the final error aggregation.
- Send single videos, audio files, and photos directly to the requesting chat. Replace the progress message with the upload or reply to the request in quiet mode. Cache the returned `file_id` and keep the message ID for later caption edits. Cache hits reuse `file_id`. Only inline edits and albums stage new files in `[chat].receiver_chat_id`. Count both cached and uncached items when deciding whether to stage an album.
- Render one playlist failure report after final delivery. Count confirmed sends, keep the original item indices for failed downloads and failed Telegram batches, and put diagnostics in a single expandable quote within the Telegram text limit. A failed format candidate is not a count of network retries.
- Inline search and URL previews use the requester’s locale and personal Telegram caching.
- Every download error message ends with the link the user sent, through `progress::with_link`, so the user still sees what failed after deleting their own message. A failed playlist item line also names that item's URL, and playlist progress names the current item's URL. The `/shazam` caption already carries the link, so errors prefixed with it skip the second copy.
- Bot handlers, top-level bot interactors, and `send_media` interactors should depend on the messenger port layer, not construct Telegram methods directly.
- Keep Telegram SDK/API types isolated to the Telegram adapter. Utility string helpers such as HTML escaping may still live elsewhere, but Telegram request construction should have one source of truth.
- Menus go through `send_menu`, `edit_menu`, and `answer_callback` with the port's own `Keyboard` type. Callback data uses `#[derive(telers::CallbackData)]` structs in `bot/src/value_objects/menu.rs`; domain buttons carry a 64-bit FNV-1a fingerprint of the domain (`DomainKey`), not the domain, to stay under Telegram's 64-byte limit, and not a list position, which an old message would resolve to another domain after the list changes.
- The format chooser uses `edit_rich_menu` for native Telegram Rich Messages. Menu callbacks are answered before loading page data or editing the menu.
- A confirmed Telegram `BOT_NOT_ADMIN` rejection is exposed as `MessengerError::AdministratorRequired`. If an ephemeral menu send fails this way, send a localized plain explanation in the group and leave the command intact. For a group `/start`, use the same greeting and source count as the main menu, followed by the administrator notice in a separate paragraph. Other send failures keep their existing error handling; this does not send a public menu or a private-chat fallback.
- Group menus use Telegram ephemeral messages, addressed only to the initiating user. Register commands only for private chats, never for group scopes. Ordinary group `/start` and `/lang` require bot administrator rights for a private response. Incoming ephemeral messages can authorize a reply through `ReplyParameters.ephemeral_message_id`. Ordinary group `/start` commands are deleted best-effort only after successful menu delivery; failed menu sends leave the command intact. Never fall back to a public menu. Group callbacks require an ephemeral ID and a matching native `receiver_user`; missing metadata is rejected. Personal settings are loaded from `OwnChatConfig`; `CreateChatMiddleware` creates missing personal profiles for ordinary group users through the existing `SaveChat` path. Language (including `/lang <code>`) and media title, caption, and source link visibility follow the user's config.
- Chat resolution for callbacks uses the SDK's prepared `event_chat` context in chat creation and menu access; `Update::chat()` alone does not include callback messages. FSM uses the same SDK context and remains scoped by chat and user.
- Visibility commands in groups update the sender's personal settings. Confirm them with a Telegram ephemeral message and delete ordinary commands after confirmed delivery when permissions allow. For an ordinary command, a confirmed `BOT_NOT_ADMIN` rejection permits a public confirmation reply.
- Excluded domains are read and changed for the actual destination chat. Each menu or domain action interactor checks `MenuAccess` before performing its action; handlers call only their action interactor. Group domain screens, mutations, typed input and legacy `/add_ed`/`/rm_ed` require current administrator rights from `MessengerPort::is_chat_administrator`; API errors deny access. The Telegram adapter uses `getChatAdministrators` with a five-second absolute deadline. Denied actions return without mutation; handlers still return `Finish` rather than falling through into automatic downloads.
- The add-domain prompt is `telers` FSM state (`MenuState::DomainInput`) in `MemoryStorage`, armed by the add screen and cleared by every other menu screen. FSM stores only the waiting state. `MenuMessageCache` keeps the group prompt ID in Redis, scoped by chat and user, with a fifteen-minute TTL and a two-second I/O deadline. Typed input edits the cached private menu. A cache miss or cache error sends a plain result notice to the user in a private chat if possible; domain mutations always retain the original group ID. Do not send a group-domain keyboard into that private chat. Callback denials use `answer_callback`; failed private delivery is logged without a public group fallback. The state has no TTL and does not survive a restart; a command typed while it waits still runs as a command.
- Current known exceptions that use `telers::Bot` directly: `ReactionMiddleware`, `worker::clear_reaction`, startup `SetMyCommands`, and `TelegramFileDownloader` (`getFile`). Do not add new ones.

### Bot Handler / Interactor Boundary

- Handlers are Telegram inbound adapters.
- A handler should:
  - extract Telegram input
  - inject one action interactor
  - call it
  - return `EventReturn::Finish`
- Access decisions and their user-facing denials belong inside the action interactor. A handler must not invoke a preliminary authorization interactor before its action. Filters and middleware only retrieve data or filter updates; the existing `CreateChatMiddleware` persistence is an exception. Do not combine authorization, persistence, filters, and middleware in one object.
- Do not let handlers orchestrate business flow across multiple top-level interactors or services again.
- Handler-facing orchestration lives in `bot/src/interactors/`:
  - `start`, `stats`, `config`, `lang`, `menu`, `inline_query`, `shazam`
  - `enqueue_download` (the only download interactors handlers call)
  - `video`, `audio`, `photo`, `auto`, `chosen_inline` (run by the worker, not by handlers)
- Lower-level reusable building blocks live under `bot/src/services/`, not in the interactor namespace:
  - `chat`
  - `download`
  - `downloaded_media`
  - `file_download`
  - `get_media`
  - `messenger`
  - `menu_access`
  - `menu_message_cache`
  - `node_router`
  - `progress_throttle`
  - `queue`
  - `send_media`
  - `yt_toolkit`
- Top-level interactors may call these services.
- Services must not call top-level interactors.
- `auto` classifies a bare link video -> audio -> photo, or audio -> video -> photo for `[audio_first].domains`, and reuses the type-specific interactors through `prefetched` metadata; `AutoQuiet` is the group-chat variant with no progress messages.

### Format Selection

- In private chats and groups, `/format` and `/f` without a link open the video preferences Rich Message with a Back button to the main menu. Settings → Video format edits the existing menu and Back returns to Settings. Preference edits keep the destination from the message's Back button. The sender's resolution, codec and container preferences are stored in their `chat_configs` row and copied to ordinary video jobs. Only `GetMediaInfo` applies these preferences, ranking by height, codec and container in that order. Auto prefers 1080p. Keep higher resolutions available as fallbacks. `DownloadMedia` must not reject an otherwise valid source on resolution alone, including direct album videos. Keep the actual width and height in the upload metadata. These settings require no FSM data.
- `/format <url>` and `/f <url>`, also usable in a reply to a link, open a Rich Message with video and audio choices for one media item. In groups the chooser, preferences and catalog errors are ephemeral. Confirm queues a public group download without reusing the ephemeral ID for progress, then removes the chooser. The format job uses the requester’s config at confirmation time, including link visibility, and a separate destination chat in `JobTarget::Command`. Audio options show the native source format and use the standard M4A output. Best available uses the default strategy. Exact format choices still require a matching source and must fit the file size limit.
- `ListMediaFormats` fetches native video and audio choices with yt-dlp and returns a `MediaFormatCatalog` with typed metadata. If a configured replacement URL fails extraction, retry the original URL with the remaining lookup budget. Authentication and geo-restriction errors go through node failover. The bot checks the Telegram file cache using the source ID, canonical URL and exact format from the catalog. On a miss, `DownloadMedia` bypasses snapsave, resolves fresh source data and verifies the selected format. The bot validates the output before uploading.
- `media` and `media_formats` store structured metadata keyed by the requested URL, requested audio language and file-size limit. The catalog index uses a URL digest, and lookups and updates compare the full URL. The catalog also stores the source media ID and its canonical URL. `overwrite=true` refreshes the list. Format buttons carry stable database IDs. A removed choice redraws the menu and waits for another choice.
- The single selected choice is marked with a filled radio indicator in the Rich Message. `telers` FSM uses `MemoryStorage` and `UserInChat` with the `format` destiny to hold the request, message ID and choice. Each user has one active format menu until download confirmation, a newer menu or a bot restart. The Download button appears after selection. Confirm checks the stored choice, clears the selection and replaces the menu with a preparing notice before reading the catalog. In private chats the worker edits that same message.
- Exact selections carry the catalog format ID, source identity and `SelectedFormat` descriptor in `DownloadJob.selected_media`. A known `FORMAT_UNAVAILABLE` response reopens the menu in the private progress message or sends the requester a new ephemeral menu in the group. Personalized downloads check the cache for the chosen rendition after metadata lookup. Both paths use `downloaded_media.media_format_id`. A format discovered through preferences has no catalog position until it appears in the explicit chooser. The default strategy still uses the existing `NULL` cache entries.
- Keep format commands in the private command scope, use the format router without acknowledgment reactions, and update all locales. Use SeaORM or SeaQuery builders for database queries and migrations.

### Telegram Guest Mode

- Enable Guest Mode in BotFather to receive `guest_message` updates from chats where the bot is not a member.
- Guest updates require an explicit mention of this bot in the current message text or caption before download handling. Mentions in the replied-to message do not count; incidental replies are ignored. Resolve the bot username once through the messenger adapter when configuring routing.
- Guest handlers reuse the existing URL filter, blacklist and URL-cleaning middleware, then call `enqueue_download::EnqueueGuestDownload`. Links follow the same literal-text/direct-reply parsing as other message downloads; command parameters are not applied.
- Guest updates bypass `CreateChatMiddleware`: guest chat IDs belong to a separate namespace and must not create or look up ordinary chat settings. Use the sender's locale and a default `ChatConfig` with `tg_id: 0` for the queued download.
- `MessengerPort::answer_guest` sends a text placeholder and returns its confirmed inline message ID. Only then enqueue an ordinary inline auto job; the existing worker handles media, post text and errors. Without an accepted link in the current message or its direct reply, do not answer or enqueue.
- Guest query IDs are not stored or reserved in Redis. Do not add guest-specific TTLs, retries, media-selection rules or error formatting.
- Guest usage is documented on the menu's `HelpGuest` screen and included in the group `/help` response. Keep it alongside the existing inline-mode help in all locales.

### Bot DI Style

- Keep the current generic DI style around `Messenger`.
- Required request-container extensions and registered dependencies are invariants: retrieve them with `unwrap()`. Handle failures of the operations themselves separately.
- The composition root (`bot/src/di_container.rs`) uses Froodi fragments for configuration, Telegram messenger, node router, interactors, database, and queue providers; `init::<Messenger>` composes them into one registry.
- The composition root builds `TelegramMessenger`, but top-level interactors should be wired generically over `Messenger` rather than directly against the concrete adapter type.
- If you add a new top-level interactor, register it in the `interactors_registry` fragment and keep the same generic pattern.
- Anything the worker needs must be resolvable from a request scope of the container, since jobs run outside the telers update pipeline.

### Cookie-assignment Controller

- reads cookie files mounted into its own pod
- discovers downloader nodes through the headless downloader service DNS using `downloader_client`
- checks node availability with `NodeCapabilities.GetStatus` using the cookie-manager token
- lists node cookies with `NodeCookieManager.ListNodeCookies` and treats successful status plus cookie-list responses as worker availability for new assignments during the cycle
- removes stale unassigned cookies from nodes
- pushes free cookies to eligible nodes with `NodeCookieManager.PushCookie`
- keeps assignments in memory only

### Downloader Auth Boundary

Downloader nodes use separate bearer tokens for separate RPC surfaces.

- `Downloader`, `MusicResolver`, and `SongRecognizer` accept any token listed in downloader config `[auth].node_tokens`.
- `NodeCapabilities` accepts any token listed in `[auth].node_tokens` or the cookie-manager token.
- `NodeCookieManager` uses the cookie-manager token only.
- `[auth].node_tokens` must not be empty; the node refuses to start otherwise.
- Each bot config must only contain one normal node token, and that token must be present in downloader `[auth].node_tokens`.
- The cookie-assignment config must only contain the cookie-manager token.
- Do not give the bot the cookie-manager token.

### Adding Another Bot

New messenger bots should be separate applications, not modes inside the Telegram bot.

- Add a new crate such as `bot_discord` when another messenger is needed.
- The new bot should depend on `downloader_client` directly for downloader DNS discovery, mTLS setup, node routing, failover, media info, download streams, DRM resolution, and song recognition.
- Do not depend on the existing `bot` crate from another bot.
- Add an independent chart for the new bot. Copying `charts/bot` as a starting point is acceptable, but remove resources that are not needed by the new bot.
- The current `charts/bot` PostgreSQL, RustFS, Valkey, migrations, Telegram Bot API, yt-toolkit, and upload cache resources are Telegram-bot runtime choices, not mandatory shared infrastructure for every bot.
- Another bot may be simple and have no database, queue, or upload cache.
- If another bot needs a cache, design it around that messenger's remote media identifiers. Do not reuse Telegram `file_id` semantics as shared state.
- Each bot must have its own config Secret and client TLS certificate.
- Each bot config should contain exactly one normal downloader token, and downloader config `[auth].node_tokens` must include that token.
- Never give a bot the cookie-manager token.
- Keep downloader nodes and cookie assignment shared only through `downloader_client`, gRPC, mTLS, and Kubernetes service discovery.

### Downloader Node

- exposes `Downloader`, `NodeCapabilities`, `NodeCookieManager`, `MusicResolver`, and `SongRecognizer` gRPC services on `[server].address`
- limits concurrent downloads with a semaphore of `[server].max_concurrent`; a full node answers `RESOURCE_EXHAUSTED` with `Node is at capacity`
- owns capacity admission through its semaphore; the execution task holds its owned permit through cleanup, and status derives active downloads from the semaphore's available permits. Bot status polling is only a routing and observability hint, and `RESOURCE_EXHAUSTED` makes the client try another node
- maps known-ended `yt-dlp` source-context failures (login required, geo restriction, anti-bot) to `ABORTED` so the client may try another node within the same job
- stores assigned cookies only in `/tmp/cookies`, one file per domain (`/tmp/cookies/<domain>.txt`, `www.` stripped)
- clears `/tmp/cookies` on startup
- reports supported domains from currently assigned in-memory cookie state
- never pulls cookies on its own
- media sources by type:
  - video and audio: `yt-dlp`, with `[yt_dlp].extractor_args` and the `yt-pot-provider` sidecar for YouTube; do not add `player_skip=configs`, it breaks adaptive YouTube formats
  - Coub: when yt-dlp selects separate video and audio tracks, loop the local video during the merge until the audio ends. Apply any crop during the merge and probe the result for its duration because the source reports a single cycle.
  - For automatic links without explicit `items` or `crop`, set `allow_mixed_album` on the video and photo probes. Use complete, ordered 2–10 item posts from SnapSave or gallery-dl. Gallery-dl can return a complete mixed album during the photo probe or when yt-dlp lacks the requested stream. A single direct `photo` format identifies a photo. Cache each attachment by its own type and stable source position, stage missing files, restore playlist order and put the shared caption on the first successful item even if every video failed.
  - Photo posts with music: try a slideshow only when the primary resolver lacks the requested stream. In auto mode only the video probe may try it. Set `skip_slideshow` for the audio probe and the final video retry. Identify a single complete post with ordered photos and one soundtrack from `gallery-dl --resolve-json` events, without a domain or extractor allowlist. Reject multiple posts and incomplete results. Request `extractor.instagram.audio=merged` for direct audio. Keep the original post ID and group files by shared post or story ID when a music block replaces the file-level ID. Probe missing track duration before rendering. Render one MP4 in `DownloadMedia` with FFmpeg. The photo playlist limit does not apply to slides inside a video. Skip post enrichment for newly generated slideshows and after successful TikTok media delivery.
  - photo: `GetMediaInfo` returns the `direct_url` and Telegram fetches it for the first send. If Telegram explicitly rejects the URL fetch, use `DownloadMedia` to fetch the same image on the node and stream it to the existing photo upload. For an entirely rejected mixed group, stage the URL photos and resend that group by file ID. Never fall back after an ambiguous send or a partial group delivery.
  - Instagram/Facebook without a cookie: snapsave (`[snapsave].enabled`), which yields direct CDN URLs downloaded through `ffmpeg` remux (video), audio extraction (audio), or the CDN URL as the photo `direct_url`; failed resolution falls back to native `yt-dlp` (video/audio) or `gallery-dl` (photo) on the original URL, bypassing domain replacements. A disabled snapsave still uses the domain-replace rule. A successful resolution without the requested media type returns `NOT_FOUND` unless the photo post yields a slideshow or soundtrack
  - Spotify: `spotdl` (`[spotdl].enabled`) resolves a track, album, or playlist to YouTube URLs; the bot then downloads those
  - `/shazam`: `songrec` (`[songrec].enabled`) with `[songrec].max_audio_size` as the gRPC decoding limit
- applies `[[replace_domains.<video|audio|photo>]]` regex rules only when the node has no cookie for the domain
- applies the first matching `[[user_agents]]` rule (subdomains match) to `yt-dlp` and direct fetches
- formats: video prefers `bv+ba` with combined fallback, audio prefers `ba` with `wa` and `b*` fallbacks; non-fragmentable single formats with a known positive duration are piped from `yt-dlp` stdout straight into the stream without an intermediate file. If duration is missing or zero, probe the finished download with the existing `ffprobe` helper before sending metadata to the bot
- `GetMediaInfo` with `media_type="post"` returns native text, author and source/context in `MediaInfoResponse.posts`; post metadata never triggers video format extraction or downloads. Cookie-free sources already supported by the enabled snapsave resolver use its native description and the original source URL. Missing caption or author metadata is not synthesized; the current snapsave parser does not expose Instagram captions or authors. Other requests use native `gallery-dl --resolve-json` with `text-tweets=true`, `quoted=true`, and a ten-post limit; preserve text-only Directory events. The first pass disables conversations to identify the requested post. An optional native `conversations=true` pass shares the same four-second metadata budget and joins preceding context by existing native IDs, keeping the requested post first and excluding subsequent replies. Post extraction does not use domain replacements. Do not add source-specific extractors, URL construction, or thread-order rules. Source links use native metadata or the original request URL.
- media bytes pass through bounded chunk channels on both downloader and bot sides, so a slow Telegram upload backpressures file streaming instead of buffering the whole media in memory; do not replace these channels with unbounded media queues
- Every admitted downloader RPC has a hard 360-second total bound across external execution, postprocessing, and streaming. Progress and direct-download file growth are reported to the bot but never reset this bound. Process groups are terminated on timeout or cancellation. A playlist may exceed six minutes because each item has its own deadline.
- Thumbnail embedding uses the existing Lofty blocking task. It cannot be cancelled once started, so it retains the semaphore permit until it exits, even after RPC cancellation. The remote process lifetime bound applies to external media processes, not a stuck blocking filesystem/tag rewrite.
- Bot download progress ends when `Meta` makes the upload session available, not when all bytes have streamed. Inline uploads must be able to consume the bounded media channel before byte forwarding finishes. Thumbnail streams close before media-byte forwarding can block.
- `DownloadChunk.progress` always contains numeric progress fields encoded as JSON. Localize the download and playlist headings. Keep the numbers below them in one line with decimal points, MB, MB/s, and ETA in seconds for every language. Changes to speed or ETA alone do not count as progress.
- Honors `max_file_size` from the request, capped by the node's own `[yt_dlp].max_file_size`. Mixed playlists include oversized items separately with the effective limit. Size errors carry that limit in gRPC metadata.

## Current Download Flow

The bot does not run `yt-dlp` directly.

Auto jobs first use the existing media classification, cache and delivery path. After classification they look up native post text and context before delivery, with a shared four-second deadline for extraction and any context lookup. Final media sends return their actual Telegram message IDs; staging uploads still return file IDs. Post text edits the delivered media's caption through the messenger adapter. Each post uses its own expandable blockquote. Text is truncated with an ellipsis to Telegram's 1,024 UTF-16-unit caption limit; text-only posts use one message capped at 4,096 units. When there is context, each quote includes its author when available. The main post ends with the localized source link when links are visible. Generated source links honor the existing link visibility setting. The main source link stays outside the quotes and counts toward the text limit. Post delivery reuses the existing messenger text operations and the generic caption edit; it has no separate post transport API. Native context uses the remaining space after the main post text. Inline edits keep the existing media. Failed optional extraction or edits do not trigger another media download/send. If classification finds no media, native text-only post delivery is attempted before the ordinary error fallback. Explicit typed commands do not request post metadata. Text is truncated before HTML escaping, and source URLs unavailable from native metadata are not synthesized. A single video in a regular chat can be expanded before delivery when the original post contains one matching video and the complete ordered photo list. Use the existing mixed-album sender with the selected video and direct photo URLs. On metadata failure or timeout, continue with the classified media. Skip album expansion for inline media, explicit item ranges, crops, and playback offsets.

1. A handler validates the update and calls an `enqueue_download` interactor, which writes a `DownloadJob` to the Valkey stream.
2. A worker pulls the job, opens a request scope, and runs the matching interactor (`video`, `audio`, `photo`, `auto`, or `chosen_inline`).
3. `get_media` checks the existing PostgreSQL file cache. Ordinary entries can match media IDs and display IDs in a URL before extraction. Generic extractor results without a catalog format ID use an exact cache ID derived from the requested page, media ID and playlist position, since manifest filenames can repeat across pages.
4. For Spotify links the interactor resolves DRM-free URLs through `MusicResolver` first.
5. The bot resolves active downloader node IPs via Kubernetes DNS.
6. The interactor asks `NodeRouter` for a downloader node, preferring one with a cookie for the domain.
7. The bot connects to the chosen node over gRPC using mTLS and the downloader DNS name as SNI.
8. The downloader fetches metadata (`GetMediaInfo`) or downloads media (`DownloadMedia`).
9. The downloader streams progress, then thumbnail and media bytes back to the bot.
10. The bot forwards media and thumbnail streams to Telegram, stores the returned `file_id` in the cache, and clears the acknowledgment reaction.

Source titles and descriptions are stored as nullable text in `downloaded_media` alongside the file ID, regardless of caption visibility. The cache also records when an extractor supplies native post text in the description field. Each item's title appears in an expandable quote, with the optional description in the same quote when captions are enabled. Escape source titles, render source description Markdown emphasis and HTTP(S) links as Telegram HTML, and count rendered text toward the caption limit. Native post text stays visible with captions off. TikTok captions follow the caption preference, including for automatic post lookup. Prepare display titles from the source metadata before delivery and keep the original titles for filenames and audio tags. Automatic downloads can include native post text and context, with the title in the main post quote. Shared album captions use the first nonblank display title in source order. The nullable title override in `chat_configs` follows the application default of visible when unset. Captions are off for new profiles, and existing boolean choices are preserved. Existing cache rows can acquire titles and descriptions on a fresh download or `overwrite=true`. Native post chains and text-only posts use uncached post extraction.

## Current Stream Contract

Proto file: [proto/proto/downloader.proto](proto/proto/downloader.proto)

`DownloadMeta` currently includes:

- `ext`
- `width`
- `height`
- `duration`
- `has_thumbnail`
- optional `audio_title` and `audio_artist`

Keep the original container's `creation_time` through FFmpeg remuxes and audio extraction when supported. Do not substitute publication or download time for creation time.

For audio, use the same yt-dlp data for the embedded tags and Telegram, including fresh metadata for exact format selections. Prefer the track name and artist credits, then the source title and creator or uploader. Use `release_year` or the year from `release_date` for the release year. Keep yt-dlp's native album and track number tags. Prefer the largest square thumbnail for artwork, followed by the primary thumbnail and existing fallbacks. If a node omits either audio field, the bot falls back to the original title or uploader for that field. Existing cached Telegram files keep their tags until a fresh download.

`DownloadChunk` currently supports:

- `meta`
- `progress`
- `data`
- `thumbnail_data`
- `complete`

`DownloadMedia` stream order is currently:

1. zero or more `progress`
2. one `meta`
3. zero or more `thumbnail_data` (only when `has_thumbnail` is true)
4. one or more `data`
5. one `complete` after successful downloader execution and streaming

`meta` is deliberately sent late: after the download succeeded and the output file was validated, or, for piped streaming, at the first media byte. The client (`downloader_client::download_media`) forwards pre-`meta` progress through a callback and returns a `DownloadSession` at `meta`, so a known-terminal candidate failure surfaces before an upload starts and can try another format. Ambiguous transport stops fallback and does not cause later Redis re-execution. Do not emit `meta` early.

A stream error is known-terminal only when the downloader attaches `x-download-terminal: true` after its execution future has ended. A bare gRPC status code is insufficient: Tonic can report an HTTP/2 transport failure as `INTERNAL`. Unmarked stream errors stop node and format fallback.

The client treats `complete` itself as the terminal success signal; premature EOF or a malformed chunk is reported as an invalid stream and stops fallback. The downloader appends the terminal success/error item after its bounded media channel, so a client that pauses reading cannot block the execution task or hide a terminal timeout. The bot's own per-media deadline reports a timeout, while retaining the same no-fallback policy because cancellation does not confirm remote cleanup. Only the downloader's exact pre-admission `RESOURCE_EXHAUSTED` response permits capacity failover.

For ordinary downloads, `GetMediaInfo` sends each entry's raw info JSON split in two: `MediaEntry.raw_info_json` holds the keys every format shares, once per entry, and `MediaFormatEntry.raw_format_json` holds only the keys that format adds. `yt-dlp` prints a full info copy per selected format, so sending the copies whole repeats the `formats` list for every format. The bot merges the two back into the full JSON for `DownloadRequest.raw_info_json`. Exact downloads use `DownloadRequest.exact_format` and resolve raw metadata on the node that serves `DownloadMedia`.

`GetMediaInfo` responses may be large; the client decoding limit is 30 MiB. The downloader accepts requests up to 30 MiB because `DownloadMedia` sends raw metadata back to the node. `RecognizeSong` requests are capped at 25 MiB on the client and `[songrec].max_audio_size` on the node.

Do not change any of this casually. If you change it, update bot, `downloader_client`, and downloader together.

## Thumbnail Rules

This is a current invariant.

- The downloader may embed the thumbnail into the final media file.
- The downloader also streams the thumbnail separately to the bot.
- The bot must pass the thumbnail to Telegram as a stream.
- Do not save the thumbnail to a temp file just to upload it.
- `MediaForUpload` uses `thumb_stream`, not `thumb_path`.

## Node Routing

Important behavior:

- node input comes from DNS, not static config
- prefer nodes with cookies for the target domain, then fall back to any node
- skip nodes that are unavailable; cached capacity is only a ranking hint, because only node-side semaphore admission can determine whether a node is full at dispatch time
- among candidates pick the lowest projected utilization `(active + 1) / max_concurrent`; ties break by fewer active downloads, then larger capacity, then address
- node status is a polling hint for selection and `/stats`; concurrent admission is enforced only by the downloader node semaphore
- retry another node on initial `RESOURCE_EXHAUSTED`; an `UNAVAILABLE`, cancellation, or transport failure for `DownloadMedia` is an uncertain execution outcome and must stop failover rather than start a duplicate on another node
- treat `UNAUTHENTICATED` as a configuration error and surface it as node unavailability to users
- treat known-ended `ABORTED` downloader responses as node-context failures and try other nodes within the same job; if every node fails that way, report the source-site rejection rather than "nodes busy"

Keep download node selection, downloader-node failover, and downloader RPC adapter logic centralized in:

- [`downloader_client/src/router.rs`](downloader_client/src/router.rs)
- [`downloader_client/src/selection.rs`](downloader_client/src/selection.rs)
- [`downloader_client/src/handle.rs`](downloader_client/src/handle.rs)
- [`downloader_client/src/retry.rs`](downloader_client/src/retry.rs)
- [`downloader_client/src/media_info.rs`](downloader_client/src/media_info.rs)
- [`downloader_client/src/download.rs`](downloader_client/src/download.rs)
- [`downloader_client/src/resolve.rs`](downloader_client/src/resolve.rs)
- [`downloader_client/src/recognize.rs`](downloader_client/src/recognize.rs)
- [`downloader_client/src/cookie_assignment.rs`](downloader_client/src/cookie_assignment.rs)

The bot re-exports that crate through `bot/src/services/node_router.rs`, and the cookie-assignment controller keeps its own assignment policy, but DNS discovery, mTLS channel setup, auth request construction, and downloader RPC adapters must stay in `downloader_client`.

## Cookie Lifecycle

The bot no longer owns cookie distribution.

- Cookie files are mounted only into the cookie-assignment deployment.
- Source cookie layout in the repo is `cookies/<domain>/<cookie-id>.txt`; `*.txt` is gitignored.
- `scripts/sync-cookies-secret.sh` (via `just k8s-sync-cookie-assignment-cookies`) flattens entry names to `<domain>__<cookie-id>.txt`; `__` is reserved and nested directories are rejected.
- The cookie-assignment runtime reads `/app/cookies`, accepting the repository's domain directories and flattened Kubernetes Secret entries.
- `cookie_id` is tracked as `<domain>/<cookie-id>.txt` so file names may repeat across domains without colliding.
- Cookie assignments are in-memory only inside the cookie-assignment controller.
- At most one cookie per domain is assigned to a node; free cookies go to the eligible worker with the fewest cookies, then fewest domains, then lowest address.
- The controller assignment cycle currently:
  1. loads source cookies from `/app/cookies`
  2. resolves downloader nodes from DNS
  3. checks each node through `NodeCapabilities.GetStatus` using the cookie-manager token
  4. loads each node's current cookie IDs through `NodeCookieManager.ListNodeCookies`
  5. revokes cookies whose source file disappeared
  6. releases stale in-memory assignments and removes unassigned cookies from nodes
  7. assigns free cookie files to eligible nodes and pushes them via `NodeCookieManager.PushCookie`
- Downloader nodes remain passive:
  - they never pull cookies
  - they clear `/tmp/cookies/` at startup
  - they keep cookies only for process lifetime
- If DNS returns no workers, or no worker returned a cookie list, the controller skips the cycle and keeps previous assignments.
- If `GetStatus` or `ListNodeCookies` fails for a worker, the controller keeps that worker's existing assignments but does not assign new cookies to it during that cycle.

If you change cookie file layout, node cookie semantics, or assignment policy, update both this file and the cookie-assignment code.

## Bot Interactor Constraints

When changing bot logic:

- keep top-level interactor names stable unless there is a strong reason not to
- keep handlers thin and transport-focused
- prefer changing internals in top-level interactors, services, and router layers instead of pushing orchestration back into handlers
- keep quiet-mode behavior structurally separate when it has different presentation rules
- keep any new work that must survive a restart inside a `DownloadJob`, not in memory

## Error Message Style

Static error and status messages should use capitalized sentence case.

Use:

- `Invalid token`
- `Node is at capacity`
- `File exceeds max file size`

Avoid variants such as `invalid token`.

## Build, Lint, and Test

- Prefer `cargo check -p <crate>` for iteration; full `cargo clippy --all-targets` and `cargo test` across the workspace are heavy.
- `just lint` runs clippy with `clippy::pedantic`; `just fmt` uses nightly `rustfmt` with the repo `rustfmt.toml`.
- Bot database tests use `testcontainers` to start PostgreSQL and apply `migration`, so they need a working Docker socket.
- Tests must use synthetic fixtures. Never copy production domains, ids, or titles into tests.
- Add tests for meaningful behavior and regressions; avoid tests that only repeat constants or field assignments.
- Construct JSON with `serde_json::json!`, including test fixtures; serialize it only where a string is required. Do not assemble JSON objects with string literals or `format!`.
- Do not name custom entity fields after keys `yt-dlp` or `gallery-dl` already emit (for example `direct`); they collide when the raw info JSON is merged.

## Known Limitations

These are accepted for now. Do not "fix" them in passing without discussing the design.

- Downloader cookie storage is one file per domain in `/tmp/cookies/<domain>.txt`, which is what enforces "at most one cookie per domain per node".
- Interactor input DTOs and `DownloadJob` carry Telegram-shaped identifiers (`chat_id`, `message_id`, `inline_message_id`).
- Inbound transport extraction is handler-side; there is no separate inbound adapter layer.
- Telegram delivery is best-effort. Waiting jobs survive bot restarts while Redis data is retained, but interrupted pending jobs may be lost: stale cleanup discards them without re-execution. Telegram sends can have ambiguous outcomes. Configured-TTL done markers only suppress duplicate handling of the same job ID after they are written; they do not guarantee delivery or exactly-once sends.
- UUID-based dispatcher consumer names can leave inactive Redis consumer records after process restarts. Monitor Valkey storage; consumer cleanup must not remove consumers that still own pending entries.

## Change Rules

When modifying this workspace:

- keep the bot and downloader on one gRPC protocol version. They are always deployed together.
- preserve compatibility with existing database records and migrations
- keep downloader and cookie-assignment RPC expectations in sync
- keep `DownloadJob` backward compatible with jobs already in the stream
- do not reintroduce cookie-assignment logic into the bot
- keep shared cert-manager bootstrap resources in the infra chart, not an app chart
- add new user-facing text to all locale files
- update this file if architecture or invariants change

## First Places To Read

If you are making download-related changes, start here:

- [proto/proto/downloader.proto](proto/proto/downloader.proto)
- [downloader_client/src/router.rs](downloader_client/src/router.rs)
- [downloader_client/src/client.rs](downloader_client/src/client.rs)
- [downloader_client/src/retry.rs](downloader_client/src/retry.rs)
- [downloader_client/src/media_info.rs](downloader_client/src/media_info.rs)
- [downloader_client/src/download.rs](downloader_client/src/download.rs)
- [downloader_client/src/resolve.rs](downloader_client/src/resolve.rs)
- [bot/src/services/get_media.rs](bot/src/services/get_media.rs)
- [bot/src/services/download/media.rs](bot/src/services/download/media.rs)
- [downloader/src/grpc/downloader.rs](downloader/src/grpc/downloader.rs)
- [downloader/src/grpc/capabilities.rs](downloader/src/grpc/capabilities.rs)
- [downloader/src/grpc/cookie_manager.rs](downloader/src/grpc/cookie_manager.rs)
- [downloader/src/services/ytdl.rs](downloader/src/services/ytdl.rs)
- [downloader/src/services/snapsave.rs](downloader/src/services/snapsave.rs)
- [downloader/src/services/spotdl.rs](downloader/src/services/spotdl.rs)
- [bot/src/services.rs](bot/src/services.rs)
- [bot/src/interactors/video.rs](bot/src/interactors/video.rs)
- [bot/src/interactors/audio.rs](bot/src/interactors/audio.rs)
- [bot/src/interactors/auto.rs](bot/src/interactors/auto.rs)
- [bot/src/interactors/chosen_inline.rs](bot/src/interactors/chosen_inline.rs)
- [bot/src/interactors/inline_query.rs](bot/src/interactors/inline_query.rs)
- [bot/src/di_container.rs](bot/src/di_container.rs)

If you are making queue or worker changes, start here:

- [bot/src/entities/download_job.rs](bot/src/entities/download_job.rs)
- [bot/src/services/queue.rs](bot/src/services/queue.rs)
- [bot/src/worker.rs](bot/src/worker.rs)
- [bot/src/interactors/enqueue_download.rs](bot/src/interactors/enqueue_download.rs)
- [charts/bot/templates/valkey-cluster.yaml](charts/bot/templates/valkey-cluster.yaml)

If you are making song recognition changes, start here:

- [bot/src/interactors/shazam.rs](bot/src/interactors/shazam.rs)
- [bot/src/services/file_download.rs](bot/src/services/file_download.rs)
- [downloader_client/src/recognize.rs](downloader_client/src/recognize.rs)
- [downloader/src/grpc/song_recognizer.rs](downloader/src/grpc/song_recognizer.rs)
- [downloader/src/services/songrec.rs](downloader/src/services/songrec.rs)

If you are making PostgreSQL backup or object-storage chart changes, start here:

- [charts/bot/templates/postgres-cluster.yaml](charts/bot/templates/postgres-cluster.yaml)
- [charts/bot/templates/postgres-backup-object-store.yaml](charts/bot/templates/postgres-backup-object-store.yaml)
- [charts/bot/templates/postgres-scheduled-backup.yaml](charts/bot/templates/postgres-scheduled-backup.yaml)
- [charts/bot/templates/rustfs-stateful-set.yaml](charts/bot/templates/rustfs-stateful-set.yaml)
- [charts/bot/templates/rustfs-service.yaml](charts/bot/templates/rustfs-service.yaml)
- [charts/bot/templates/rustfs-bucket-bootstrap-job.yaml](charts/bot/templates/rustfs-bucket-bootstrap-job.yaml)

If you are making cookie-assignment changes, start here:

- [cookie_assignment/src/main.rs](cookie_assignment/src/main.rs)
- [cookie_assignment/src/service.rs](cookie_assignment/src/service.rs)
- [cookie_assignment/src/cookies.rs](cookie_assignment/src/cookies.rs)
- [downloader_client/src/cookie_assignment.rs](downloader_client/src/cookie_assignment.rs)
- [scripts/sync-cookies-secret.sh](scripts/sync-cookies-secret.sh)
- [charts/cookie-assignment/templates/cookie-assignment-deployment.yaml](charts/cookie-assignment/templates/cookie-assignment-deployment.yaml)
