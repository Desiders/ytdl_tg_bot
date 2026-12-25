<div align="center">

<h1><code>ytdl_tg_bot</code></h1>

<h3>
A Telegram bot for downloading media and post text
</h3>

</div>

Telegram: [@yv2t_bot](https://t.me/yv2t_bot)

## Contents

- [Features](#features)
- [Commands](#commands)
- [Local Development](#local-development)
- [Checks](#checks)
- [Kubernetes Deployment](#kubernetes-deployment)
- [Operations](#operations)
- [Backups and Recovery](#backups-and-recovery)
- [Chart font notices](#chart-font-notices)

## Features

- Auto media-type detection — send a link and the bot picks video / audio / photo for you
- Video download
- Audio downloads with the track title, artist, album, release year, track number and cover art when available
- Photo download
- Playlist download
- Post text and quote/reply context — added after automatic media delivery, with text-only posts supported where the source provides metadata
- Inline mode (auto / video / audio)
- Guest mode — mention the bot in a chat where it is not a member to download one media file
- Song recognition (`/shazam`) — identify a track from an audio, voice, video or video note, then download it
- Cookie-free Instagram / Facebook downloads (via [`snapsave-parser`](https://github.com/Desiders/snapsave-parser))
- Spotify tracks, albums and playlists — resolved to DRM-free sources via [`spotdl`](https://github.com/spotDL/spotify-downloader)
- Broad platform support — YouTube, TikTok, Instagram, Facebook, Twitter/X, Spotify, VK, Bluesky, Coub and more
- Persistent download queue — waiting jobs survive bot restarts; interrupted jobs are discarded without replay
- Cached re-sends — already downloaded media is reused by Telegram `file_id` without downloading it again
- Language selection (English, Russian, Ukrainian, Arabic, Spanish, Persian, Hindi, Indonesian, Brazilian Portuguese, and Vietnamese)
- Media crop
- Skip download param
- Random media
- Reactions on supported links
- Stats
- Exclude domains list

## Commands

| Command | Description |
| --- | --- |
| `@bot <url>` or a mention in a reply | Download one file in guest mode with automatic media-type detection |
| `/vd`, `/video` | Download video with progress messages |
| `/format`, `/f` | Set video preferences or choose a video or audio format for a link |
| `/ad`, `/audio` | Download audio |
| `/pd`, `/photo` | Download photo |
| `/rv`, `/ra` | Random video or audio from the configured domains |
| `/shazam`, `/sh` | Recognize a song from a voice, audio, video or video note, using a reply or media caption, then download it |
| `/add_ed`, `/rm_ed` | Exclude or re-include a domain for the current chat; administrators only in groups |
| `/change_link_visibility` | Show or hide the source link in captions |
| `/change_title_visibility` | Show or hide media titles |
| `/change_caption_visibility` | Show or hide media captions |
| `/stats` | Cache, node, queue and chat statistics |
| `/lang [code]` | Open the language menu or select a language by code (`en`, `ru`, `uk`, `ar`, `es`, `fa`, `hi`, `id`, `pt`, `vi`) |
| `/start` | Open the button menu for settings, language, excluded domains, help and stats |
| `/help` | In a private chat, open the help menu; in groups, show help text with all arguments |

Commands are registered only for private chats. In groups, send `/start`, `/format` or `/lang`
manually to open a menu visible only to you. The bot must be an administrator to send
this private response; an ordinary `/start` is deleted after successful menu delivery
when permissions allow.
If the bot lacks administrator rights, it replies in the group explaining that they
are required to open the menu.
Language, video format, media titles, media captions, and source link visibility are personal settings.
You can type the visibility commands in groups. The bot tries a private confirmation and
deletes the command when Telegram permits it. If Telegram requires administrator rights
for the private confirmation, the bot replies publicly to the command.
In a forum, both confirmations go to the topic where you sent the command.
Managing the group's excluded domains also requires current administrator permissions, checked
again when a domain is submitted. Button notifications are visible only to the person who clicked.
If the menu context expires, the bot tries to send the result in a private chat.

A bare link in a private chat is downloaded automatically with media-type detection; in groups the same happens silently. In groups, add `yv2t_bot=false` to the URL query to skip automatic downloading.

To pick one of several links, quote it when replying with `/vd`, `/ad`, `/pd` or `/f`.
Otherwise the bot takes the first link. A URL in the command takes priority.
Mark the link as a spoiler to hide the resulting photo, video or album.

A link ending in `?t=125`, `&t=2m5s` or `#t=125` opens the full video at 2:05.
An explicit `crop` takes priority. The bot keeps the original creation date when
the source file and output format support it.

Send `/format` on its own or open **Settings → Video format** to
set your preferred resolution, codec and container. **Auto** prefers 1080p.
If the requested resolution is unavailable, the bot tries lower resolutions first.
It can use a higher resolution if needed. The file size limit still applies.

For a single download, send `/format <url>` or reply to a link with `/f`. Choose one
video or audio format and tap **Download**. In groups, only you see the menu, and
everyone sees the downloaded file. Use `/format [overwrite=true] <url>` to refresh the list.

Send a link to a photo post with music, with or without `/vd`, to get an MP4
slideshow when the photos and soundtrack are available.
Use `/pd` for the photos or `/ad` for the soundtrack.

Titles are on by default. Media descriptions are off for new profiles. Existing profiles
keep their saved caption preference. Change either preference under **Settings**. A title
appears in an expandable quote on its own or above the visible text. Native post text
stays visible with captions off, and automatic downloads can include post context with
one expandable quote per post. TikTok captions follow the caption preference. Cached files
retain their descriptions for users who show captions. The quote omits title previews that
yt-dlp generates from TikTok captions. The bot omits standard auto-generated YouTube music
descriptions. Use `overwrite=true` to refresh a cached file without a title or description.
Photo requests select up to ten images by default; video and audio requests select one unless
an `items` range is specified. Inline mode sends one media item.

Send a post link without `items` or `crop` to receive photos and videos together in one album
when the source lists all 2–10 attachments in order. The first item carries the shared
caption, using the first available title in attachment order.

Enable **Guest Mode** in BotFather to accept mentions in chats where the bot is not a member.
Mention the bot with a media URL, or mention it in a reply to a message containing one; the
bot uses automatic detection and sends one media item through the inline delivery flow.
The menu explains this under **Help → Guest mode**.

Arguments go in square brackets after the command, for example `/vd [lang=ru,items=1:3:1,crop=00:01:30-,overwrite=true]`. Inline mode (`@bot <url>` or `@bot <title>`) supports `lang` and `overwrite`.

## Local Development

You need Docker with Compose v2, `just`, and OpenSSL 3. Run commands from the repository root.

### Prepare

Copy the examples; existing files are preserved:

```bash
cp -n .env.example .env
cp -n configs/config.example.toml configs/config.toml
cp -n configs/downloader.example.toml configs/downloader.toml
cp -n configs/cookie_assignment.example.toml configs/cookie_assignment.toml
```

In `configs/config.toml`, set `[bot].token` from [BotFather](https://t.me/BotFather) and
`[chat].receiver_chat_id` to a chat accessible to the bot. For a private receiver chat, send
`/start` to the bot first. Update these existing sections:

```toml
[database]
host = "postgres"
user = "bot"
password = "bot"
database = "api"

[redis]
host = "valkey"
user = "admin"
password = "valkey"

[telegram_bot_api]
url = "http://telegram-bot-api:8081"
file_server_url = "http://telegram-bot-api-files:8080"
work_dir = "/var/lib/telegram-bot-api"
```

Keep the other template values. In `.env`, set `TELEGRAM_API_ID` and `TELEGRAM_API_HASH` from
[my.telegram.org](https://my.telegram.org).
If the database ports are occupied, change `POSTGRES_PORT` or `VALKEY_PORT` in `.env`.

In `configs/downloader.toml`, enable `[spotdl].enabled` for Spotify,
`[snapsave].enabled` for cookie-free Instagram/Facebook, and `[songrec].enabled` for `/shazam`
if you need these features. They are disabled in the template.

Stop other instances using the same bot token. If this bot previously used the cloud API,
call [`logOut`](https://core.telegram.org/bots/api#logout) before starting the local server.

Optional cookies go in `cookies/<domain>/<cookie-id>.txt`.

### Run

```bash
just docker-compose-up
```

The command builds and starts the stack and shows logs from every service. Migrations run
automatically; the migration container exiting with status 0 is expected. Press Ctrl+C to stop
all services and keep their data. Run the same command again after code or config changes.

### Regenerate Database Models

SeaORM generates models from the PostgreSQL schema. New migrations in `migration/src/`
must be registered in `migration/src/lib.rs`; the
[migration generator](migration/README.md#migrator-cli) does this automatically.
Apply them before regenerating models.

Install the CLI version used in `Cargo.lock` once (requires Rust on the host):

```bash
cargo install sea-orm-cli --version 2.0.4 --locked
```

With the Compose stack running, open another terminal in the repository root. Replace
`<db-user>`, `<db-password>`, and `<db-name>` with `[database].user`, `[database].password`,
and `[database].database` from `configs/config.toml`:

```bash
just docker-compose-migration up

DATABASE_URL="postgres://<db-user>:<db-password>@$(docker compose port postgres 5432)/<db-name>" \
    sea-orm-cli generate entity \
        -o bot/src/database/models \
        --date-time-crate time \
        --with-prelude none \
        --banner-version patch \
        --entity-format dense && \
    rm -f bot/src/database/models/mod.rs
```

The database address uses the published port from Compose, including any `POSTGRES_PORT`
override. Modules are declared in `bot/src/database/models.rs`, so remove the generated
`mod.rs` and add a `pub mod` declaration there for each new table.

## Checks

Run checks from the host:

```bash
cargo check -p bot            # or downloader, downloader_client, cookie_assignment
just lint                     # clippy::pedantic across the workspace
just fmt                      # nightly rustfmt
cargo test -p downloader_client
cargo test -p bot             # database tests start PostgreSQL via testcontainers and need Docker
```

## Kubernetes Deployment

This guide assumes Kubernetes, Helm, and a working image registry. If you are deploying from this repository instead of using already-published images, build and push the images first.

### 1. Prerequisites

Required local tools:

- `kubectl`
- `helm`
- `just`

Check local tools:

```bash
kubectl version --client
helm version
just --version
```

Cluster components:

- `cert-manager`
- CloudNativePG `1.26+`; use `1.29+` for new installs
- Barman Cloud CNPG-I Plugin installed in the same namespace as the CloudNativePG operator
- Valkey operator (`valkey-operator`) for the durable download queue

Install `cert-manager`:

```bash
helm install cert-manager oci://quay.io/jetstack/charts/cert-manager \
  --version v1.20.2 \
  --namespace cert-manager \
  --create-namespace \
  --set crds.enabled=true \
  --wait

kubectl rollout status deployment/cert-manager -n cert-manager
kubectl rollout status deployment/cert-manager-webhook -n cert-manager
kubectl rollout status deployment/cert-manager-cainjector -n cert-manager
```

Install CloudNativePG:

```bash
kubectl apply --server-side -f \
  https://raw.githubusercontent.com/cloudnative-pg/cloudnative-pg/release-1.29/releases/cnpg-1.29.0.yaml

kubectl rollout status deployment/cnpg-controller-manager -n cnpg-system
```

Install the Barman Cloud CNPG-I Plugin:

```bash
kubectl get deployment -n cnpg-system cnpg-controller-manager \
  -o jsonpath="{.spec.template.spec.containers[*].image}{'\n'}"

kubectl apply -f \
  https://github.com/cloudnative-pg/plugin-barman-cloud/releases/download/v0.12.0/manifest.yaml

kubectl rollout status deployment/barman-cloud -n cnpg-system
```

Install the Valkey operator (backs the durable download queue):

```bash
helm repo add valkey https://valkey.io/valkey-helm/
helm repo update

helm install valkey-operator valkey/valkey-operator \
  -n valkey-operator-system --create-namespace

kubectl get pods -n valkey-operator-system -l app.kubernetes.io/instance=valkey-operator
```

Final checks:

```bash
kubectl get crd certificates.cert-manager.io
kubectl get crd clusters.postgresql.cnpg.io
kubectl get crd objectstores.barmancloud.cnpg.io
kubectl get crd valkeyclusters.valkey.io
kubectl get deploy -n cert-manager
kubectl get deploy -n cnpg-system
kubectl get deploy -n valkey-operator-system
```

### 2. Namespace

```bash
export NAMESPACE=dev
kubectl create namespace "${NAMESPACE}" --dry-run=client -o yaml | kubectl apply -f -
```

Use `NAMESPACE=prod` for production.

### 3. Required Secrets

Create these once. These commands are safe to re-run because they render YAML client-side and apply it.

```bash
kubectl -n "${NAMESPACE}" create secret generic telegram-bot-api \
  --from-literal=api_id='<telegram api id>' \
  --from-literal=hash='<telegram api hash>' \
  --dry-run=client -o yaml | kubectl apply -f -

kubectl -n "${NAMESPACE}" create secret generic db \
  --from-literal=username='admin' \
  --from-literal=password='<db password>' \
  --dry-run=client -o yaml | kubectl apply -f -

kubectl -n "${NAMESPACE}" create secret generic db-superuser \
  --from-literal=username='postgres' \
  --from-literal=password='<db superuser password>' \
  --dry-run=client -o yaml | kubectl apply -f -

kubectl -n "${NAMESPACE}" create secret generic s3 \
  --from-literal=access-key-id='rustfsadmin' \
  --from-literal=secret-access-key='<at least 8 characters>' \
  --dry-run=client -o yaml | kubectl apply -f -

kubectl -n "${NAMESPACE}" create secret generic valkey \
  --from-literal=password='<valkey password>' \
  --dry-run=client -o yaml | kubectl apply -f -
```

The `s3` Secret is used by the internal RustFS backup store and CNPG backup plugin. The chart creates a single-node RustFS instance and bootstraps the `backups` bucket automatically.

### 4. Config Files

Create local config files if they do not exist:

```bash
cp -n configs/config.example.toml configs/config.toml
cp -n configs/downloader.example.toml configs/downloader.toml
cp -n configs/cookie_assignment.example.toml configs/cookie_assignment.toml
```

Edit these files before installing:

- `configs/config.toml`
- `configs/downloader.toml`
- `configs/cookie_assignment.toml`

Required config checks:

- `configs/config.toml` has the real Telegram bot token.
- `[chat].receiver_chat_id` is a chat accessible to the bot. For a private receiver chat, send `/start` to the bot first.
- Database credentials in `configs/config.toml` match the `db` Secret.
- `[database].host` is `postgres-rw`, and `[database].database` matches `postgres.database` in `charts/bot/values.yaml` (`api` by default).
- Normal downloader token from `configs/config.toml` `[download].node_token` is listed in `configs/downloader.toml` `[auth].node_tokens`.
- Cookie-manager token matches in `configs/downloader.toml` `[auth].cookie_manager_token` and `configs/cookie_assignment.toml` `[download].cookie_manager_token`.
- `configs/config.toml` `[redis].host` matches the Valkey service name (`valkey` with the bundled operator; confirm with `kubectl get svc -n "${NAMESPACE}"` after the `ValkeyCluster` reconciles).
- `configs/config.toml` `[redis].user` is `admin` and `[redis].password` matches the `valkey` Secret's `password`.
- `configs/config.toml` `[telegram_bot_api]` keeps `file_server_url` and `work_dir` when using the bundled local Bot API server; remove both only when pointing `url` at `https://api.telegram.org`.
- For the bundled server, `[telegram_bot_api].url` is `http://telegram-bot-api:8081` and `file_server_url` is `http://telegram-bot-api:8080`.
- Default in-cluster service URLs are correct if all charts are installed into the same namespace.

Optional downloader features are off by default in `configs/downloader.toml`; enable the ones you need:

- `[spotdl].enabled` — Spotify links.
- `[snapsave].enabled` — cookie-free Instagram / Facebook (optionally through `[snapsave].proxy`).
- `[songrec].enabled` — `/shazam`.
- `[[user_agents]]` — per-domain `User-Agent` overrides for yt-dlp.
- `[[replace_domains.<video|audio|photo>]]` — domain rewrites used when the node has no cookie for the site.

### 5. Optional Cookies

Cookie files are optional. Put them here if you have them:

```text
cookies/<domain>/<cookie-id>.txt
```

The sync helper also creates an empty cookie Secret when no cookie files exist.

### 6. Install

Install order matters:

```bash
just helm-install-infra "${NAMESPACE}"

just k8s-update-bot-config "${NAMESPACE}"
just helm-install-bot "${NAMESPACE}"

kubectl wait -n "${NAMESPACE}" --for=condition=Ready --timeout=5m clusters.postgresql.cnpg.io/postgres
just k8s-migration "${NAMESPACE}" up

just k8s-update-downloader-config "${NAMESPACE}"
just helm-install-downloader "${NAMESPACE}"

just k8s-update-cookie-assignment-config "${NAMESPACE}"
just k8s-sync-cookie-assignment-cookies "${NAMESPACE}"
just helm-install-cookie-assignment "${NAMESPACE}"
```

Notes:

- `infra` creates the shared internal CA issuer.
- `bot` creates PostgreSQL, Valkey, RustFS, Telegram Bot API with its file server, yt-toolkit, and the bot Deployment.
- `k8s-migration` runs DB migrations after PostgreSQL exists.
- The bot pod can restart until PostgreSQL is ready and migrations have run.
- `downloader` creates the headless downloader service and worker pods.
- `cookie-assignment` distributes cookies to downloader nodes and is safe with an empty cookie inventory.

### 7. Verify

```bash
kubectl get pods -n "${NAMESPACE}"
kubectl get certificates -n "${NAMESPACE}"
kubectl get clusters.postgresql.cnpg.io -n "${NAMESPACE}"
kubectl get backups.postgresql.cnpg.io -n "${NAMESPACE}"
kubectl get scheduledbackups.postgresql.cnpg.io -n "${NAMESPACE}"
kubectl get objectstores.barmancloud.cnpg.io -n "${NAMESPACE}"
kubectl get valkeyclusters.valkey.io -n "${NAMESPACE}"
kubectl get secret -n "${NAMESPACE}" telegram-bot-api db db-superuser s3 valkey bot-config downloader-config cookie-assignment-config cookie-assignment-cookies
```

Logs:

```bash
just k8s-logs-bot "${NAMESPACE}"
just k8s-logs-downloader "${NAMESPACE}"
just k8s-logs-cookie-assignment "${NAMESPACE}"
just k8s-logs-db "${NAMESPACE}"
just k8s-logs-valkey "${NAMESPACE}"
just k8s-logs-telegram-api "${NAMESPACE}"
just k8s-logs-yt-toolkit "${NAMESPACE}"
just k8s-logs-pot-provider "${NAMESPACE}"
```

## Operations

Upgrade charts:

```bash
just helm-upgrade-infra "${NAMESPACE}"
just helm-upgrade-bot "${NAMESPACE}"
just helm-upgrade-downloader "${NAMESPACE}"
just helm-upgrade-cookie-assignment "${NAMESPACE}"
```

Refresh configs:

```bash
just k8s-update-bot-config "${NAMESPACE}"
just k8s-update-downloader-config "${NAMESPACE}"
just k8s-update-cookie-assignment-config "${NAMESPACE}"
```

Refresh cookies:

```bash
just k8s-sync-cookie-assignment-cookies "${NAMESPACE}"
just k8s-rollout-cookie-assignment "${NAMESPACE}"
```

Scale downloader nodes:

```bash
just scale-downloader "${NAMESPACE}" 3
```

Run migrations:

```bash
just k8s-migration "${NAMESPACE}" up
```

Run a different migration command:

```bash
just k8s-migration "${NAMESPACE}" down
```

Reach the database from your machine:

```bash
just k8s-port-forward-db "${NAMESPACE}"
```

To regenerate models after applying migrations, use the SeaORM CLI command in
[Regenerate Database Models](#regenerate-database-models). Replace its `DATABASE_URL`
assignment with `postgres://<db-user>:<db-password>@127.0.0.1:5432/<db-name>`, using the
credentials from the cluster's `db` Secret and `[database].database` from `configs/config.toml`.

## Backups and Recovery

### Manual Backup Check

```bash
kubectl -n "${NAMESPACE}" delete backup postgres-manual-backup --ignore-not-found

cat > /tmp/postgres-manual-backup.yaml <<'EOF'
apiVersion: postgresql.cnpg.io/v1
kind: Backup
metadata:
  name: postgres-manual-backup
spec:
  cluster:
    name: postgres
  method: plugin
  pluginConfiguration:
    name: barman-cloud.cloudnative-pg.io
EOF

kubectl -n "${NAMESPACE}" create -f /tmp/postgres-manual-backup.yaml
kubectl -n "${NAMESPACE}" get backup postgres-manual-backup -w
```

### How Barman backup config is applied

This project does not require you to manually set Barman environment variables inside the PostgreSQL pod.

The bot chart applies backup configuration in three steps:

1. The `s3` Secret provides credentials:
   - `access-key-id`
   - `secret-access-key`
2. `charts/bot/templates/postgres-backup-object-store.yaml` creates a `barmancloud.cnpg.io/v1` `ObjectStore` using:
   - `s3.endpointURL`
   - `s3.destinationPath`
   - credentials from the `s3` Secret
3. `charts/bot/templates/postgres-cluster.yaml` attaches that object store to the `postgres` cluster through `spec.plugins`, and `charts/bot/templates/postgres-scheduled-backup.yaml` creates the scheduled backup.

Current defaults from `charts/bot/values.yaml`:

- object store name: `postgres-backup-store`
- destination path: `s3://backups/`
- endpoint URL: `http://s3:9000`
- backup schedule: `0 0 3 * * *`

To inspect the applied backup config:

```bash
kubectl -n "${NAMESPACE}" get objectstores.barmancloud.cnpg.io postgres-backup-store -o yaml
kubectl -n "${NAMESPACE}" get cluster postgres -o yaml
kubectl -n "${NAMESPACE}" get scheduledbackup postgres-backup -o yaml
kubectl -n "${NAMESPACE}" get secret s3 -o yaml
```

If you change backup credentials or endpoint settings:

1. Update the `s3` Secret.
2. Update Helm values if `endpointURL`, `destinationPath`, or object-store naming changed.
3. Run:

```bash
just helm-upgrade-bot "${NAMESPACE}"
```

Use these shell exports for manual S3 checks with `mc` or `aws` CLI in a debug pod in the application's namespace:

```bash
export AWS_ACCESS_KEY_ID='<value from s3 secret access-key-id>'
export AWS_SECRET_ACCESS_KEY='<value from s3 secret secret-access-key>'
export AWS_ENDPOINT_URL='http://s3:9000'
```

Those exports are not consumed by the PostgreSQL pod directly in this setup; they are only for your manual tooling.

### How to use the backups

In this setup, backups are used for recovery, not for direct browsing from PostgreSQL.

The normal restore flow is:

1. Keep the original `postgres` cluster untouched.
2. Create a new cluster, for example `postgres-restore`.
3. Bootstrap that new cluster from the backup object store.
4. Connect to the restored cluster and inspect or export data from it.

Important:

- Recovery is not in-place. Do not try to “restore over” the running `postgres` cluster.
- The backup object store keeps base backups and WAL archives.
- The restored cluster does not need to archive WALs back to the bucket unless you explicitly configure that.

Example restore manifest for this project:

```bash
cat > /tmp/postgres-restore.yaml <<'EOF'
apiVersion: postgresql.cnpg.io/v1
kind: Cluster
metadata:
  name: postgres-restore
spec:
  instances: 1
  storage:
    size: 3Gi
  superuserSecret:
    name: db-superuser
  bootstrap:
    recovery:
      source: origin
  externalClusters:
    - name: origin
      plugin:
        name: barman-cloud.cloudnative-pg.io
        parameters:
          barmanObjectName: postgres-backup-store
          serverName: postgres
EOF

kubectl apply -n "${NAMESPACE}" -f /tmp/postgres-restore.yaml
kubectl get clusters.postgresql.cnpg.io -n "${NAMESPACE}"
kubectl get pods -n "${NAMESPACE}" -l cnpg.io/cluster=postgres-restore -w
```

When the restored cluster is ready, connect to it:

```bash
export RESTORE_POD="$(kubectl get pod -n "${NAMESPACE}" \
  -l cnpg.io/cluster=postgres-restore,role=primary \
  -o jsonpath='{.items[0].metadata.name}')"

kubectl exec -it -n "${NAMESPACE}" "${RESTORE_POD}" -- psql -U postgres -d api
```

Then you can:

- inspect tables
- run queries
- export data with `pg_dump`
- compare restored data with the live cluster

Example `pg_dump` inside the restored pod:

```bash
kubectl exec -it -n "${NAMESPACE}" "${RESTORE_POD}" -- \
  pg_dump -U postgres -d api > /tmp/postgres-restore.sql
```

If you need point-in-time recovery instead of the latest state, add a recovery target:

```yaml
bootstrap:
  recovery:
    source: origin
    recoveryTarget:
      targetTime: "2026-04-16T21:55:00Z"
```

If you no longer need the restored cluster:

```bash
kubectl delete cluster postgres-restore -n "${NAMESPACE}"
```

### Restore from an external SQL dump

This is a different flow from Barman recovery.

Use this when you already have a dump file outside CNPG/Barman, for example from `pg_dump`.

Use a temporary cluster if possible. Do not import unknown dumps directly into the live `postgres` cluster.

Plain SQL dump:

```bash
kubectl exec -i -n "${NAMESPACE}" -c postgres "${RESTORE_POD}" -- \
  psql -U postgres -d api < /path/to/dump.sql
```

Gzipped SQL dump:

```bash
gunzip -c /path/to/dump.sql.gz | \
kubectl exec -i -n "${NAMESPACE}" -c postgres "${RESTORE_POD}" -- \
  psql -U postgres -d api
```

Custom-format dump created with `pg_dump -Fc`:

```bash
cat /path/to/dump.dump | \
kubectl exec -i -n "${NAMESPACE}" -c postgres "${RESTORE_POD}" -- \
  pg_restore -U postgres -d api --clean --if-exists
```

Notes:

- plain `.sql` dumps are restored with `psql`
- custom-format dumps are restored with `pg_restore`

## Chart font notices

```text
Fonts distributed with the bot

Gelasio: Copyright 2022 The Gelasio Project Authors (https://github.com/SorkinType/Gelasio)
Noto Mono: Copyright 2007 Google Inc. All Rights Reserved.
Noto Sans: Copyright 2015 Google Inc. All Rights Reserved.
Noto Sans Devanagari: Copyright 2022 The Noto Project Authors (https://github.com/notofonts/devanagari)
Noto Sans Arabic: Copyright 2022 The Noto Project Authors (https://github.com/notofonts/arabic)

This Font Software is licensed under the SIL Open Font License,
Version 1.1.

This license is copied below, and is also available with a FAQ at:
http://scripts.sil.org/OFL

-----------------------------------------------------------
SIL OPEN FONT LICENSE Version 1.1 - 26 February 2007
-----------------------------------------------------------

PREAMBLE
The goals of the Open Font License (OFL) are to stimulate worldwide
development of collaborative font projects, to support the font
creation efforts of academic and linguistic communities, and to
provide a free and open framework in which fonts may be shared and
improved in partnership with others.

The OFL allows the licensed fonts to be used, studied, modified and
redistributed freely as long as they are not sold by themselves. The
fonts, including any derivative works, can be bundled, embedded,
redistributed and/or sold with any software provided that any reserved
names are not used by derivative works. The fonts and derivatives,
however, cannot be released under any other type of license. The
requirement for fonts to remain under this license does not apply to
any document created using the fonts or their derivatives.

DEFINITIONS
"Font Software" refers to the set of files released by the Copyright
Holder(s) under this license and clearly marked as such. This may
include source files, build scripts and documentation.

"Reserved Font Name" refers to any names specified as such after the
copyright statement(s).

"Original Version" refers to the collection of Font Software
components as distributed by the Copyright Holder(s).

"Modified Version" refers to any derivative made by adding to,
deleting, or substituting -- in part or in whole -- any of the
components of the Original Version, by changing formats or by porting
the Font Software to a new environment.

"Author" refers to any designer, engineer, programmer, technical
writer or other person who contributed to the Font Software.

PERMISSION & CONDITIONS
Permission is hereby granted, free of charge, to any person obtaining
a copy of the Font Software, to use, study, copy, merge, embed,
modify, redistribute, and sell modified and unmodified copies of the
Font Software, subject to the following conditions:

1) Neither the Font Software nor any of its individual components, in
Original or Modified Versions, may be sold by itself.

2) Original or Modified Versions of the Font Software may be bundled,
redistributed and/or sold with any software, provided that each copy
contains the above copyright notice and this license. These can be
included either as stand-alone text files, human-readable headers or
in the appropriate machine-readable metadata fields within text or
binary files as long as those fields can be easily viewed by the user.

3) No Modified Version of the Font Software may use the Reserved Font
Name(s) unless explicit written permission is granted by the
corresponding Copyright Holder. This restriction only applies to the
primary font name as presented to the users.

4) The name(s) of the Copyright Holder(s) or the Author(s) of the Font
Software shall not be used to promote, endorse or advertise any
Modified Version, except to acknowledge the contribution(s) of the
Copyright Holder(s) and the Author(s) or with their explicit written
permission.

5) The Font Software, modified or unmodified, in part or in whole,
must be distributed entirely under this license, and must not be
distributed under any other license. The requirement for fonts to
remain under this license does not apply to any document created using
the Font Software.

TERMINATION
This license becomes null and void if any of the above conditions are
not met.

DISCLAIMER
THE FONT SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO ANY WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT
OF COPYRIGHT, PATENT, TRADEMARK, OR OTHER RIGHT. IN NO EVENT SHALL THE
COPYRIGHT HOLDER BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
INCLUDING ANY GENERAL, SPECIAL, INDIRECT, INCIDENTAL, OR CONSEQUENTIAL
DAMAGES, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF THE USE OR INABILITY TO USE THE FONT SOFTWARE OR FROM
OTHER DEALINGS IN THE FONT SOFTWARE.

headless-fonts library

MIT License

Copyright (c) 2026 PathScale

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

The font files in assets/fonts are licensed separately under the SIL Open Font License 1.1; see the license files next to them.
```
