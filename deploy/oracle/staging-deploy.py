#!/usr/bin/env python3
"""Root-operated Oracle staging, with checkout code confined to staging containers."""
import argparse
import base64
from contextlib import ExitStack, contextmanager
import fcntl
import functools
import hashlib
import http.client
import io
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import urllib.request
import uuid

from portal_assets import STATIC_PATHS

ROOT = Path('/opt/oteryn-staging')
# The only production path this CLI may observe, and only via production_idle().
PRODUCTION_STATE = Path('/opt/oteryn-oracle/state/actions')
PROJECT = 'oteryn-staging'
REPO = 'https://github.com/Oteryn/Oteryn-Platform.git'
REVISION = 'org.opencontainers.image.revision'
# Labels are part of the image config, so the image ID covers both values.
RECIPE = 'com.oteryn.staging.recipe-sha256'
BUILD_EVIDENCE = 'runtime-image.json'
# The only value host.json may give portal_image.
PORTAL_IMAGE = 'ghcr.io/oteryn/oteryn-full-stack-portal'
PORTAL_IMAGE_STATUS = 'portal-image-status'
PULL_TIMEOUT = 1800
PLAYWRIGHT_VERSION = '1.58.2'
CARGO_REGISTRY = 'registry+https://github.com/rust-lang/crates.io-index'
# Match the temporary upstream TOML parser fix pinned in portal-rs/Cargo.toml.
ASKAMA_PATCH_REV = '3863808cf594054f7644979ed92caaafc878f378'
ASKAMA_PATCH_SOURCE = f'git+https://github.com/askama-rs/askama?rev={ASKAMA_PATCH_REV}#{ASKAMA_PATCH_REV}'
ASKAMA_PATCH_PACKAGES = {'askama', 'askama_derive', 'askama_macros', 'askama_parser'}
HUNT_JOURNAL_CONTRACT = 'OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md'
STAGING_PORTAL = '/usr/local/bin/staging-portal'
SHA_RE = re.compile(r'[0-9a-f]{40}')
DEPLOY_ONLY = '--deploy-only'
RESULT_CODES = {'passed': 0, 'failed': 1}
RUN_RE = re.compile(r'[0-9a-f]{40}(?:\.[0-9a-f]{32})?')
ATTEMPT_RE = re.compile(r'[0-9a-f]{32}')
SSH_ENV = 'OTERYN_STAGING_SSH'
SPEC_RE = re.compile(r'specs/[A-Za-z0-9_-][A-Za-z0-9._/-]{0,199}\.spec\.mjs')
CRATE_RE = re.compile(r'[A-Za-z0-9_][A-Za-z0-9_-]{0,99}')
CARGO_FAILURE = re.compile(r'^test (\S{1,500}) \.\.\. FAILED$')
ORIGIN = 'https://localhost:18443'
# The owner may put https://<hostname> in ROOT/public-origin for the
# tunnel-facing portal-public service and worker email links.
PUBLIC_ORIGIN_RE = re.compile(r'https://(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}')
PORTAL_DB = 'portal_e2e_staging'
TEST_DB = 'portal_staging_crate_tests'
STAGING_PSQL = ('exec', '-T', 'postgres', 'psql', '-X', '-v', 'ON_ERROR_STOP=1',
                '-U', 'portal', '-d', PORTAL_DB)
# Optional settings of one host. See the README section "Test host".
HOST_FILE = 'host.json'
LIMITED_SERVICES = (
    'postgres', 'mail', 'portal', 'portal-public', 'worker', 'ingress', 'sample-feed',
    'character-services', 'staging-gateway', 'cloudflared',
)
LIMITS_COMPOSE = 'limits.compose.json'
# With `edge` in host.json, only the listener relay joins the edge network, at
# the address and under the name that the Caddyfile and Game expect there.
EDGE_NETWORK = 'oteryn-oracle_private'
EDGE_SUBNET = '172.18.0.0/16'
EDGE_RELAY_ADDRESS = '172.18.0.12'
EDGE_UPSTREAM = 'platform'
EDGE_GATEWAY_BIND = '0.0.0.0:8081'
# The gateway takes the client from X-Forwarded-For, but only from this address
# of the relay. So the relay must carry the gateway port for nobody but the edge,
# which overwrites that header. The filter and the trust are generated together.
EDGE_ADDRESS = '172.18.0.10'
EDGE_RELAY_NET_ADDRESS = '172.21.255.251'
# The relay of staging.compose.yml, plus the source check on the gateway port.
EDGE_RELAY = f"""\
const net = require('node:net');
for (const port of process.env.STAGING_CHARACTER_SERVICES_PORTS.split(',').map(Number)) {{
  net.createServer(client => {{
    if (port === {EDGE_GATEWAY_BIND.rpartition(':')[2]} && client.remoteAddress !== '{EDGE_ADDRESS}') {{
      client.destroy();
      return;
    }}
    const portal = net.connect(port, 'portal-public');
    client.on('error', () => portal.destroy());
    portal.on('error', () => client.destroy());
    client.on('close', () => portal.destroy());
    portal.on('close', () => client.destroy());
    client.pipe(portal).pipe(client);
  }}).listen(port, '0.0.0.0');
}}
"""
# With `tunnel` set to `host`, the cloudflared of the host connects straight to
# portal-public on the internal tunnel network and is its only trusted peer.
TUNNEL_SUBNET = '172.31.254.0/29'
TUNNEL_HOST_ADDRESS = '172.31.254.1'
TUNNEL_PORTAL_ADDRESS = '172.31.254.3'
MEMORY_RE = re.compile(r'([1-9][0-9]{0,6})([mg])')
MINIMUM_MEMORY_MB = 16
# Written to the prepared configuration when host.json sets keep_database, so
# the replacement acts on the same decision as the generated configuration.
KEEP_DATABASE = 'keep-database'
DATABASE_VOLUME = f'{PROJECT}_data'
# Secrets that rows or messages already sent depend on. A deploy that keeps the
# database must keep them too.
DATABASE_KEYS = 'database-keys.json'
# Records the installation: pending until every first-install seed has run.
DATABASE_STATE = 'database-state.json'
DUMPS = 'dumps'
# Exists while a kept database may hold part of a newer schema.
MIGRATION_UNFINISHED = 'migration-unfinished'
MIGRATE_TIMEOUT = 7200
DUMPS_KEPT = 7
DUMP_MARGIN = 2 * 1024**3
MAIL_TLS_RENEWAL_SECONDS = 5 * 24 * 60 * 60
MAIL_TLS_RECEIPT = 'mail-tls-renewed'
# Features this stack cannot finish stay off:
# - Bazaar needs its own Game peer, keys and fence files.
# - The Store refuses services with coin maturity or coin operation
#   authorization on. Coin refunds need coin maturity, so refunds stay off;
#   the other staff commerce actions do not read it.
# - Game login history and the collection journal read need the Game progress
#   feed, and analytics ingest needs its Game peer.
# - Sex change is sold through the Store, not as a free portal service.
OFF = (
    'GATEWAY_NATIVE_LOGIN_ENABLED', 'GATEWAY_NATIVE_PROTOCOL3_ENABLED',
    'GAME_AUTH_NATIVE_EVIDENCE_ENABLED', 'OTERYN_CHARACTER_COMMANDS_ENABLED',
    'OTERYN_CHARACTER_COMMAND_CREATE_ENABLED', 'OTERYN_CHARACTER_CREATE_WEB_ENABLED',
    'OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED',
    'OTERYN_CHARACTER_SERVICES_SEX_CHANGE_ENABLED', 'PORTAL_CHARACTER_SERVICES_SEX_CHANGE_CAPABILITY',
    'OTERYN_COIN_MATURITY_ENABLED', 'OTERYN_COIN_OP_AUTH_ENABLED', 'OTERYN_COINS_V2_WIRE',
    'OTERYN_REFUNDS_ENABLED', 'OTERYN_COLLECTION_JOURNAL_READ_ENABLED',
    'OTERYN_ADMIN_ANALYTICS_INGEST', 'OTERYN_BAZAAR_ENABLED', 'OTERYN_BAZAAR_MODERATION', 'OTERYN_BAZAAR_PROFILES',
    'OTERYN_BAZAAR_PROMOTIONS',
    'OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED', 'PORTAL_GAME_RESTORE_NOTICE_ENABLED',
    'PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED', 'PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED',
    'PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED',
    'PORTAL_NATIVE_PROTOCOL3_ENABLED', 'PORTAL_NATIVE_RECOVERY_ENABLED',
    'PORTAL_PLAYERDATA_G9_INGEST_ENABLED', 'PORTAL_PLAYERDATA_G10_INGEST_ENABLED',
    'PORTAL_PLAYERDATA_PROGRESS_INGEST_ENABLED', 'PORTAL_ACCOUNT_CLOSURE_ENABLED',
)
# Paid services run on the portal's built-in dummy payment provider, which it
# accepts only outside production (owner decision 2026-12-22).
SANDBOX_SALES_FLAGS = (
    'OTERYN_PAYMENTS_ENABLED', 'OTERYN_WALLET_ENABLED', 'OTERYN_ACCOUNT_BALANCE_ENABLED',
    'OTERYN_SHOP_ENABLED', 'OTERYN_SHOP_TOP_UPS_ENABLED', 'OTERYN_SHOP_TEST_PAYMENTS_ENABLED',
    'OTERYN_SHOP_TRANSFERS_ENABLED', 'OTERYN_STORE_CODES_ENABLED',
    'PORTAL_COIN_PURCHASES_ENABLED', 'PANEL_PREMIUM_PAYMENTS',
    # The pass gives Premium days only, so every reward can be claimed here.
    'OTERYN_SEASON_PASS_ENABLED', 'OTERYN_SEASON_PASS_WALLET_ENABLED',
    'OTERYN_SEASON_PASS_REWARDS_ENABLED',
)
# Sandbox packages with the owner's prices of 2026-12-24, 23% VAT included:
# (key, UUIDv7, coins, price in grosze).
SANDBOX_PACKAGES = (
    ('test-coins-250', '019a0000-0000-7000-8000-0000000c0250', 250, 4834),
    ('test-coins-750', '019a0000-0000-7000-8000-0000000c0750', 750, 13456),
    ('test-coins-1500', '019a0000-0000-7000-8000-0000000c1500', 1500, 26908),
    ('test-coins-3000', '019a0000-0000-7000-8000-0000000c3000', 3000, 53820),
    ('test-coins-4500', '019a0000-0000-7000-8000-0000000c4500', 4500, 80732),
    ('test-coins-15000', '019a0000-0000-7000-8000-0000000c5000', 15000, 269103),
)
STORE_AUTHORITY = 'PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY'
STORE_IDENTITY = 'PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY'
COMMAND_IDENTITIES = 'PORTAL_CHARACTER_COMMAND_IDENTITIES'
PREMIUM_IDENTITY = 'PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_MTLS_CLIENT_IDENTITY'
STORE_GAME_KEYS = (STORE_AUTHORITY, STORE_IDENTITY, PREMIUM_IDENTITY)
STORE_KINDS = 'PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS'
# SERVICE needs the Game catalogue and scenarios first, so only an explicit
# host-file value adds it. The portal refuses COSMETIC purchases.
STORE_DEFAULT_KINDS = ('ITEM', 'PREMIUM_TIME')
STORE_ALLOWED_KINDS = (*STORE_DEFAULT_KINDS, 'SERVICE')
STORE_CATALOG = 'store-catalog.json'
STORE_CATALOG_MOUNT = '/run/store-catalog.json'
STORE_CATALOG_MAX_BYTES = 16 * 1024 * 1024
STORE_STATUS = 'store-status'
CHARACTER_TLS_FILES = (
    'OTERYN_INTERNAL_TLS_CERT_FILE', 'OTERYN_INTERNAL_TLS_KEY_FILE',
    'OTERYN_INTERNAL_TLS_CLIENT_CA_FILE',
)
NATIVE_TLS_FILES = ('OTERYN_NATIVE_TLS_CERT_FILE', 'OTERYN_NATIVE_TLS_KEY_FILE')
NATIVE_TLS_BIND = 'OTERYN_NATIVE_TLS_BIND'
NATIVE_TLS_HOST = 'OTERYN_NATIVE_TLS_HOST'
GATEWAY_BIND = 'GATEWAY_LISTEN_ADDR'
GATEWAY_TOKEN = 'OTERYN_PLATFORM_SERVICE_TOKEN_FILE'
GATEWAY_HASH = 'PORTAL_GATEWAY_TOKEN_SHA256_FILE'
CUSTODY = 'PORTAL_NATIVE_ADMISSION_KEY_CUSTODY_FILE'
WRAPPING_KEY = 'PORTAL_NATIVE_ADMISSION_KEY_WRAPPING_KEY_FILE'
WITNESS = 'GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY'
CHARACTER_STATE_DIRECTORY = '/run/character-services-state'
CHARACTER_TLS_BIND = 'OTERYN_INTERNAL_TLS_BIND'
CHARACTER_TLS_DIRECTORY = '/run/character-services-tls'
CHARACTER_COMPOSE = 'character-services.compose.json'
CHARACTER_GATEWAY_ENV = 'character-gateway.env'
CHARACTER_GATEWAY_KEYS = (
    'GATEWAY_NATIVE_LOGIN_ENABLED', 'GATEWAY_NATIVE_PROTOCOL3_ENABLED',
    GATEWAY_BIND, GATEWAY_TOKEN, 'OTERYN_PLATFORM_BASE_URL',
)
CHARACTER_KEYS = frozenset((
    'OTERYN_CHARACTER_SERVICES_ENABLED', 'OTERYN_CHARACTER_SERVICES_SCHEDULE_ENABLED',
    'OTERYN_CHARACTER_SERVICES_CANCEL_ENABLED', 'OTERYN_CHARACTER_SERVICES_RENAME_ENABLED',
    'OTERYN_CHARACTER_SERVICES_PROJECTION_ENABLED', 'OTERYN_CHARACTER_SERVICES_EXCHANGE_ENABLED',
    'OTERYN_CHARACTER_COMMANDS_ENABLED', 'PORTAL_CHARACTER_COMMANDS_ENABLED',
    'PORTAL_CHARACTER_SERVICES_EXCHANGE_ENABLED', 'PORTAL_CHARACTER_SERVICES_PROJECTION_ENABLED',
    'PORTAL_GAME_RESTORE_NOTICE_ENABLED', 'OTERYN_WALLET_ENABLED', 'OTERYN_LCFA_ENABLED',
    'OTERYN_CHARACTER_SERVICES_COMMAND_AUTHORITY', 'OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY',
    'PORTAL_CHARACTER_SERVICES_PROJECTION_AUTHORITY', 'OTERYN_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS',
    'PORTAL_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS', 'PORTAL_CHARACTER_SERVICES_FRESHNESS_SECONDS',
    'OTERYN_CHARACTER_RENAME_PRODUCT_ID', 'OTERYN_CHARACTER_RENAME_PRODUCT_VERSION',
    'OTERYN_CHARACTER_RENAME_PRICE', 'OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY',
    'PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY', 'PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY',
    'OTERYN_LCFA_SOURCE_AUTHORITY', 'PORTAL_LCFA_INTERNAL_IDENTITY',
    'PORTAL_CHARACTER_COMMAND_IDENTITIES', 'PORTAL_CHARACTER_SERVICES_IDENTITY',
    'PORTAL_GAME_RESTORE_NOTICE_IDENTITY', CHARACTER_TLS_BIND, *CHARACTER_TLS_FILES,
    'OTERYN_CHARACTER_COMMAND_CREATE_ENABLED', 'OTERYN_CHARACTER_CREATE_WEB_ENABLED',
    'OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED',
    'PORTAL_OAUTH_CONFIG', 'GATEWAY_NATIVE_LOGIN_ENABLED', 'GATEWAY_NATIVE_PROTOCOL3_ENABLED',
    'PORTAL_NATIVE_PROTOCOL3_ENABLED', 'PORTAL_GAME_TICKETS_ENABLED',
    'PORTAL_NATIVE_ADMISSIONS_ENABLED', 'PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED',
    'PORTAL_NATIVE_ADMISSION_BIND', 'OTERYN_PLATFORM_BASE_URL', GATEWAY_BIND, GATEWAY_TOKEN, GATEWAY_HASH,
    'OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED', 'OTERYN_NATIVE_DEVICE_PROJECTION_AUTHORITY',
    'GAME_AUTH_NATIVE_EVIDENCE_ENABLED', 'GAME_AUTH_NATIVE_EVIDENCE_ACTIVATED',
    'GAME_AUTH_NATIVE_EVIDENCE_MTLS_CLIENT_IDENTITY', 'GAME_AUTH_NATIVE_EVIDENCE_SOURCE_AUTHORITY',
    'GAME_AUTH_NATIVE_EVIDENCE_FRESH_ACCOUNT_PURPOSE', 'GAME_AUTH_NATIVE_EVIDENCE_FRESH_ACCOUNT_SCOPE',
    'GAME_AUTH_NATIVE_EVIDENCE_FRESH_KEY_PURPOSE', 'GAME_AUTH_NATIVE_EVIDENCE_CLOCK_UNCERTAINTY_SECONDS',
    'GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_ENABLED', 'GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES',
    'GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED', 'GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES',
    'GAME_AUTH_NATIVE_EVENT_INSTANCES_ENABLED',
    'OTERYN_IP_BANS_ENABLED', 'OTERYN_IP_BANS_POLICY_REVISION',
    'OTERYN_IP_BANS_READER_IDENTITY', 'OTERYN_IP_BANS_RESULTS_IDENTITY',
    'OTERYN_NAME_LOCK_STREAM_ENABLED', 'OTERYN_NAME_LOCK_STREAM_IDENTITY',
    'OTERYN_PREMIUM_SCROLL_GRANTS_ENABLED',
    'OTERYN_PREMIUM_SCROLL_GRANTS_IDENTITY',
    CUSTODY, WRAPPING_KEY, WITNESS, NATIVE_TLS_BIND, *NATIVE_TLS_FILES,
    NATIVE_TLS_HOST, 'OTERYN_NATIVE_TLS_MAX_CONNECTIONS',
    *STORE_GAME_KEYS, STORE_KINDS,
))
# Real data from Game over mTLS (host.json "sample_data": false). Every key is
# optional; the flags are off unless the host file or PUBLIC_FLAGS turns them on.
PROJECTIONS_ENABLED = 'PORTAL_PUBLIC_PROJECTIONS_ENABLED'
PROJECTIONS_AUTHORITY = 'PORTAL_PUBLIC_PROJECTIONS_AUTHORITY'
PROJECTIONS_SAN = 'PORTAL_PUBLIC_PROJECTIONS_SAN'
PROJECTIONS_RATE = 'PORTAL_PUBLIC_PROJECTIONS_REQUESTS_PER_MINUTE'
WORLD_DAILY_WORLDS = 'PORTAL_WORLD_DAILY_WORLDS'
PROJECTION_INGEST_FLAGS = (
    'PORTAL_DEATHS_V2_INGEST_ENABLED', 'PORTAL_GUILDS_INGEST_ENABLED', 'PORTAL_HOUSES_INGEST_ENABLED',
    'PORTAL_G4_SKILLS_INGEST_ENABLED', 'PORTAL_G4_ACHIEVEMENTS_INGEST_ENABLED',
    'PORTAL_G4_EQUIPMENT_INGEST_ENABLED', 'PORTAL_G4_OUTFIT_INGEST_ENABLED',
    'PORTAL_WORLD_DAILY_INGEST_ENABLED', 'PORTAL_STATS_WORLD_TOTALS_ENABLED',
    'PORTAL_STATS_ONLINE_INTERVALS_ENABLED',
)
PROJECTION_SERVING_FLAGS = (
    PROJECTIONS_ENABLED, 'PORTAL_GUILDS_ENABLED', 'PORTAL_HOUSES_SERVING_ENABLED',
    'PORTAL_G4_SKILLS_SERVING_ENABLED', 'PORTAL_G4_ACHIEVEMENTS_SERVING_ENABLED',
    'PORTAL_G4_EQUIPMENT_SERVING_ENABLED', 'PORTAL_G4_OUTFIT_SERVING_ENABLED',
    'PORTAL_G4_PUBLIC_SERVING_QUALIFIED', 'PORTAL_WORLD_DAILY_PUBLIC_ENABLED',
    'PORTAL_STATS_WATCHES_ENABLED', 'PORTAL_STATS_WATCHES_G4_QUALIFIED',
)
PROJECTION_KEYS = (PROJECTIONS_AUTHORITY, PROJECTIONS_SAN, PROJECTIONS_RATE, WORLD_DAILY_WORLDS,
                   *PROJECTION_INGEST_FLAGS, *PROJECTION_SERVING_FLAGS)
# World catalogue push. These keys reach only portal-public, which serves the
# /internal routes to Game.
CATALOG_PUSH = 'OTERYN_WORLD_CATALOG_PUSH_ENABLED'
CATALOG_PUBLISHERS = 'OTERYN_WORLD_CATALOG_PUBLISHERS'
CATALOG_PRIMARY = 'OTERYN_WORLD_CATALOG_PRIMARY_WORLD'
CATALOG_MAX_BYTES = 'OTERYN_WORLD_CATALOG_PUSH_MAX_BYTES'
CATALOG_UNALLOCATED = 'OTERYN_WORLD_CATALOG_PUSH_ALLOW_UNALLOCATED_EPOCH'
CATALOG_KEYS = (CATALOG_PUSH, CATALOG_PUBLISHERS, CATALOG_PRIMARY, CATALOG_MAX_BYTES, CATALOG_UNALLOCATED)
# Set for portal-public with an enabled push; without it no publication is shown.
CATALOG_PUBLICATION = 'OTERYN_WORLD_CATALOG_PUBLICATION_ENABLED'
CATALOG_MAX_LIMIT = 268435456
CHARACTER_KEYS |= frozenset((*PROJECTION_KEYS, *CATALOG_KEYS))
# The authority of staging-sample-data.sql and the ids of its worlds.
SAMPLE_AUTHORITY = 'staging-sample'
SAMPLE_WORLD_PREFIX = '019a0000-0000-7001-8000-'
# Marks a prepared stack that serves real data only.
REAL_DATA = 'real-data'
# Admin-agent transport (ADMIN_CONTROL.md). These keys reach only the services
# that use them, never the portal.env that every service shares.
ADMIN_CONTROL = 'PORTAL_ADMIN_CONTROL_ENABLED'
ADMIN_AGENTS = 'PORTAL_ADMIN_CONTROL_AGENTS_JSON'
ADMIN_OPERATIONS = 'PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS'
ADMIN_CATALOG_READS = 'PORTAL_ADMIN_CONTROL_CATALOG_READS'
ADMIN_LOST_AFTER = 'PORTAL_ADMIN_CONTROL_AGENT_LOST_AFTER_SECONDS'
ADMIN_SIGNER_FILE = 'PORTAL_ADMIN_CONTROL_SIGNER_KEY_FILE'
ADMIN_SIGNER_ID = 'PORTAL_ADMIN_CONTROL_SIGNER_KEY_ID'
ADMIN_SIGNER_NOT_BEFORE = 'PORTAL_ADMIN_CONTROL_SIGNER_NOT_BEFORE'
ADMIN_SIGNER_NOT_AFTER = 'PORTAL_ADMIN_CONTROL_SIGNER_NOT_AFTER'
ADMIN_CONTROL_KEYS = (ADMIN_CONTROL, ADMIN_AGENTS, ADMIN_OPERATIONS, ADMIN_CATALOG_READS,
                      ADMIN_SIGNER_FILE, ADMIN_SIGNER_ID, ADMIN_SIGNER_NOT_BEFORE,
                      ADMIN_SIGNER_NOT_AFTER, ADMIN_LOST_AFTER)
# Host lifecycle relay (HOST_LIFECYCLE.md). Only the staff portal reads these.
HOST_ENABLED = 'OTERYN_ADMIN_HOST_LIFECYCLE_ENABLED'
HOST_ID = 'OTERYN_ADMIN_HOST_LIFECYCLE_HOST_ID'
HOST_NODE_ID = 'OTERYN_ADMIN_HOST_LIFECYCLE_NODE_ID'
HOST_RELAY = 'OTERYN_ADMIN_HOST_LIFECYCLE_RELAY_SAN'
HOST_OPS_KEY_FILE = 'OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_FILE'
HOST_OPS_KEY_ID = 'OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_ID'
HOST_OPS_NOT_BEFORE = 'OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_NOT_BEFORE'
HOST_OPS_NOT_AFTER = 'OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_NOT_AFTER'
HOST_RECEIPT_KEY = 'OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_PUBLIC_KEY'
HOST_RECEIPT_KEY_ID = 'OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_ID'
HOST_RECEIPT_NOT_BEFORE = 'OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_NOT_BEFORE'
HOST_RECEIPT_NOT_AFTER = 'OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_NOT_AFTER'
# Optional: also allows stop and restart. A host without it keeps them off.
HOST_TRANSITIONS = 'OTERYN_ADMIN_HOST_LIFECYCLE_TRANSITIONS_ENABLED'
HOST_LIFECYCLE_KEYS = (HOST_ENABLED, HOST_ID, HOST_NODE_ID, HOST_RELAY, HOST_OPS_KEY_FILE,
                       HOST_OPS_KEY_ID, HOST_OPS_NOT_BEFORE, HOST_OPS_NOT_AFTER, HOST_RECEIPT_KEY,
                       HOST_RECEIPT_KEY_ID, HOST_RECEIPT_NOT_BEFORE, HOST_RECEIPT_NOT_AFTER,
                       HOST_TRANSITIONS)
# The desktop clients of PORTAL_OAUTH_CONFIG that a test host registers.
OAUTH_CLIENTS = 'oauth-clients.json'
# The deployed staging profile keeps the read-only public features. Sales run
# on SANDBOX_SALES_FLAGS; the Game side comes only from the host file.
PUBLIC_FLAGS = (
    'OTERYN_ACCOUNT_BADGES_ENABLED', 'OTERYN_ACCOUNT_EXPORT_ENABLED',
    'OTERYN_ATLAS_ENABLED', 'OTERYN_ATLAS_BESTIARY_ENABLED', 'OTERYN_ATLAS_DELIVERY_ENABLED',
    'OTERYN_ATLAS_SPAWNS_ENABLED', 'OTERYN_CHARACTER_PROFILES_ENABLED',
    'OTERYN_CHARACTER_SERVICES_ENABLED', 'OTERYN_COLLECTION_ENABLED',
    'OTERYN_COLLECTION_PVP_ENABLED', 'OTERYN_COLLECTION_SETS_ENABLED',
    'OTERYN_DAILY_PUZZLES_ENABLED', 'OTERYN_DOWNLOADS_ENABLED', 'OTERYN_JOURNAL_REPORTS_ENABLED',
    'OTERYN_LEAGUE_ENABLED', 'OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED', 'OTERYN_REPORTS_ENABLED',
    'OTERYN_SECURITY_WIZARD_ENABLED', 'OTERYN_SUPPORT_TICKETS', 'OTERYN_WORLD_ENABLED',
    # The rest of the production read-only profile (/opt/oteryn-portal/portal.env).
    'OTERYN_PLAYERDATA_HUNTS_READ', 'OTERYN_PLAYERDATA_PLACES_AGGREGATE',
    'PORTAL_CALCULATORS_ENABLED', 'PORTAL_CHARACTER_STATS_ENABLED',
    'PORTAL_DEATHS_ENABLED', 'PORTAL_GROWTH_RANKINGS_ENABLED', 'PORTAL_GUILDS_ENABLED',
    'PORTAL_GUILD_STATS_ENABLED', 'PORTAL_HIRELINGS_ENABLED', 'PORTAL_HOUSES_SERVING_ENABLED',
    'PORTAL_PUBLIC_PROJECTIONS_ENABLED', 'OTERYN_LCFA_ENABLED', 'OTERYN_PREMIUM_ENABLED',
    'PORTAL_ONLINE_ENABLED', 'PORTAL_PARTY_ENABLED', 'PORTAL_PUBLIC_PROFILES_ENABLED',
    'PORTAL_PUBLIC_RANKINGS_ENABLED', 'PORTAL_STATS_ENABLED', 'PORTAL_STATS_WORLD_TOTALS_ENABLED',
    'PORTAL_WIKI_ENTITIES_ENABLED', 'PORTAL_WIKI_PLACES_ENABLED', 'PORTAL_WORLDS_ENABLED',
    'PORTAL_WORLD_DAILY_PUBLIC_ENABLED', 'PORTAL_WORLD_STATS_ENABLED',
)
# Staff panel only on its own host from ROOT/admin-origin (owner decision
# 2026-11-23: the staff login is never on the player portal's host). Cookies
# are host-only, so it is a separate login session; without that file, or with
# the same host as the public portal, the staff panel stays off. Production has
# no staff host yet; this is a staging-only surface.
ADMIN_FLAGS = (
    'OTERYN_ADMIN_PANEL', 'OTERYN_ADMIN_PLAYERS', 'OTERYN_ADMIN_PLAYER_CHARACTERS',
    'OTERYN_ADMIN_CONSOLE', 'OTERYN_ADMIN_CONTROL', 'OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED',
)
# Finished features that need no Game side, switched on for a test host only
# (owner decision). A host that also holds production state gets them as false.
TEST_HOST_FLAGS = (
    'OTERYN_ACCOUNT_CONSENTS_ENABLED', 'OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED',
    # The device page appears only once the host file also turns on
    # OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED.
    'OTERYN_PANEL_NATIVE_DEVICES_ENABLED', 'OTERYN_PANEL_STORE_ORDERS_ENABLED',
    'PORTAL_PUBLIC_PROFILE_DETAILS_ENABLED', 'OTERYN_PLAYERDATA_JOURNAL_EXPORT_ENABLED',
    'PRODUCTS_ENTITLEMENTS_GENERIC_LEDGER_ENABLED',
)
# The same for staff; like ADMIN_FLAGS they stay off without a staff host.
TEST_HOST_ADMIN_FLAGS = (
    'OTERYN_ADMIN_ACCOUNT_SECURITY_EDITS_ENABLED', 'OTERYN_ADMIN_PRIVILEGED_GRANTS',
    # Analytics shows its unavailable state while ingest is off.
    'OTERYN_ADMIN_ANALYTICS_PRESENT', 'OTERYN_ADMIN_COMMERCE',
    'OTERYN_PANEL_PAYMENTS_ENABLED', 'OTERYN_PANEL_STORE_CATALOG_ENABLED',
    # Staff approve wiki records here before the wiki shows them.
    'OTERYN_WORLD_ADMIN',
)
# A mode, not a boolean: any value other than read or write is off.
DATA_BROWSER = 'OTERYN_ADMIN_DATA_BROWSER'
INTEGRITY_FLAGS = 'OTERYN_ADMIN_INTEGRITY_FLAGS'
# The staff panel's dummy payment provider, keyed by a file made on each deploy.
# Only the serving containers with a staff panel get the file and the setting naming it.
COMMERCE_COMPOSE = 'commerce.compose.json'
COMMERCE_KEY = 'commerce-test-provider.key'
# Shorter values of the character file are left readable in reports.
SENSITIVE_LENGTH = 16
STAFF_ROLES = (
    'platform_admin', 'security_admin', 'content_editor', 'moderator', 'support', 'operations',
    'game_admin', 'game_analyst', 'game_dba', 'game_master_senior', 'game_operator',
    'game_release', 'game_security', 'game_support', 'game_viewer',
)
FOUNDER = 'founder@staging.invalid'
STAFF = {FOUNDER: 'platform_admin', **{f'staff-{role.replace("_", "-")}@staging.invalid': role
                                      for role in STAFF_ROLES}}
PLAYERS = tuple(f'player-{kind}@staging.invalid' for kind in
                ('basic', 'mfa', 'premium', 'guild-leader', 'new', 'restricted'))
TOTP_ACCOUNTS = {*STAFF, 'player-mfa@staging.invalid'}
SAMPLE_SQL = 'deploy/oracle/staging-sample-data.sql'
# The catalogue the portal compiles in; read at the deployed SHA.
ADMIN_CATALOG = 'portal-rs/crates/admin/src/control/catalog.rs'
CATALOG_MINIMUM_MEMORY_MB = 1024
CATALOG_SOURCE = 'portal-rs/crates/world/src/catalog/push.rs'

# Staging has no egress, so the breached-password check could never reach the
# range API and registration and reset would fail closed (503). Every prefix is
# cached as complete; only these documented passwords count as breached, so
# black-box tests can still see the refusal. Registration is enabled here.
BREACHED_SAMPLES = ('Staging-Breached-Password-1', 'Staging-Breached-Password-2')
PASSWORD_RANGE_SQL = (
    "INSERT INTO registration_password_ranges(prefix, suffixes, expires_at, complete, complete_xact) "
    "SELECT upper(lpad(to_hex(n), 5, '0')), ARRAY[]::text[], now() + interval '30 days', true, "
    "pg_current_xact_id() FROM generate_series(0, 1048575) AS n ON CONFLICT (prefix) DO UPDATE SET "
    "suffixes = EXCLUDED.suffixes, expires_at = EXCLUDED.expires_at, complete = true, "
    "complete_xact = pg_current_xact_id();\n"
    + ''.join(
        "UPDATE registration_password_ranges SET suffixes = suffixes || "
        f"ARRAY['{digest[5:]}'], complete_xact = pg_current_xact_id() WHERE prefix = '{digest[:5]}';\n"
        for digest in (hashlib.sha1(sample.encode()).hexdigest().upper() for sample in BREACHED_SAMPLES))
)
PASSWORD_RANGE_FIXTURE = f'BEGIN;\n{PASSWORD_RANGE_SQL}COMMIT;\n'.encode()
REGISTRATION_POLICY = (
    'BEGIN;\nUPDATE registration_abuse_policy SET enabled = true WHERE singleton;\n'
    f'{PASSWORD_RANGE_SQL}COMMIT;\n'
).encode()
PASSWORD_RANGES_FRESH = (
    "SELECT count(*) = 1048576 FROM registration_password_ranges "
    "WHERE complete AND expires_at > now() + interval '7 days'"
)
# Preserve the other synthetic feeds. At epoch 1 a null authority prevents the
# sample refresher from racing the first real LCFA watermark.
GAME_LCFA_HANDOFF = b"""BEGIN;
DELETE FROM account_characters c USING account_character_snapshots s
WHERE c.account_id = s.account_id AND s.source_authority = 'staging-sample';
DELETE FROM account_character_snapshots WHERE source_authority = 'staging-sample';
UPDATE account_character_feed SET highest_epoch = '1', watermark_epoch = NULL,
    source_authority = NULL, complete_through = NULL, observed_at = NULL, updated_at = now()
WHERE id = 1 AND (highest_epoch IS NULL OR source_authority = 'staging-sample');
COMMIT;
"""
ACCOUNT_FLAGS = (
    'LOGIN', 'MFA', 'PASSKEYS', 'PASSWORD_RESET', 'SESSIONS', 'CREDENTIALS',
    'EMAIL_CHANGE', 'RECOVERY_KEYS', 'OVERVIEW_ENABLED', 'PRIVACY_ENABLED',
)


class Refusal(ValueError):
    """A diagnostic safe to persist or display."""


def parse(argv):
    parser = argparse.ArgumentParser(allow_abbrev=False)
    commands = parser.add_subparsers(dest='command', required=True)
    deploy = commands.add_parser('deploy', allow_abbrev=False)
    deploy.add_argument('sha')
    deploy.add_argument('spec', nargs='?', default='')
    mode = deploy.add_mutually_exclusive_group()
    mode.add_argument('--deploy-only', action='store_true')
    mode.add_argument('--full-suite', action='store_true')
    deploy.add_argument('--pg-tests', default=None)
    for command in ('status', 'logs'):
        commands.add_parser(command).add_argument('sha', nargs='?')
    commands.add_parser('refresh-fixtures', allow_abbrev=False)
    commands.add_parser('remove-sample-data', allow_abbrev=False).add_argument('--apply', action='store_true')
    args = parser.parse_args(argv)
    if args.command == 'remove-sample-data':
        return args.command, None, '--apply' if args.apply else '', []
    if args.command == 'refresh-fixtures':
        return args.command, None, '', []
    sha = args.sha.lower() if args.sha is not None else None
    if args.command == 'deploy' and not SHA_RE.fullmatch(sha):
        parser.error('deploy requires a full hexadecimal SHA')
    if args.command != 'deploy' and sha is not None and not RUN_RE.fullmatch(sha):
        parser.error(f'{args.command} requires a full hexadecimal SHA or attempt receipt')
    if args.command != 'deploy':
        return args.command, sha, '', []
    if args.spec and (args.deploy_only or args.full_suite or '..' in args.spec.split('/')
                      or not SPEC_RE.fullmatch(args.spec)):
        parser.error('choose --deploy-only, --full-suite or one specs/<file>.spec.mjs path')
    if args.deploy_only and args.pg_tests is not None:
        parser.error('--pg-tests requires qualification')
    crates = [] if args.pg_tests is None else args.pg_tests.split(',', 20)
    if len(crates) > 20 or any(not CRATE_RE.fullmatch(crate) for crate in crates):
        parser.error('--pg-tests requires comma-separated Cargo package names')
    return args.command, sha, DEPLOY_ONLY if args.deploy_only else args.spec, list(dict.fromkeys(crates))


def environment():
    return {
        'PATH': '/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin',
        'HOME': str(ROOT), 'LANG': 'C.UTF-8', 'DOCKER_HOST': 'unix:///var/run/docker.sock',
        'DOCKER_CONFIG': str(ROOT / 'docker'), 'DOCKER_BUILDKIT': '1',
        'GIT_CONFIG_NOSYSTEM': '1', 'GIT_CONFIG_GLOBAL': '/dev/null',
        'GIT_TERMINAL_PROMPT': '0', 'GIT_ALLOW_PROTOCOL': 'https',
    }


def run(args, *, cwd=None, data=None, env=None, timeout=180, output=False, check=True,
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL):
    result = subprocess.run(
        args, cwd=cwd or ROOT, input=data, stdin=stdin if data is None else None,
        stdout=subprocess.PIPE if output else stdout, stderr=subprocess.DEVNULL,
        env=environment() | (env or {}), timeout=timeout, check=check, umask=0o022,
    )
    if output and check:
        return result.stdout.decode('utf-8', errors='replace')
    return result


def production_idle():
    try:
        lock = (PRODUCTION_STATE / 'deployment.lock').open('rb')
    except FileNotFoundError:
        # A host with no deployment lock yet can still have a pending receipt.
        lock = None
    try:
        if lock is not None:
            fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
        if any(PRODUCTION_STATE.glob('*-pending.json')):
            raise Refusal('production has a pending deployment')
    except BlockingIOError:
        raise Refusal('production deploy is running') from None
    finally:
        if lock is not None:
            lock.close()


def host_lock(name, busy=None, *, mode=fcntl.LOCK_EX):
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    lock = (ROOT / name).open('ab')
    try:
        # Without a refusal message the caller waits for the lock.
        fcntl.flock(lock, mode | (fcntl.LOCK_NB if busy else 0))
    except BaseException as error:
        lock.close()
        if isinstance(error, BlockingIOError):
            raise Refusal(busy) from None
        raise
    return lock


def deploy_lock():
    return host_lock('deployment.lock', 'another staging deploy holds the lock')


def qualification_lock():
    return host_lock('qualification.lock', 'another staging qualification holds the lock')


@contextmanager
def receipt_lock():
    # Polls and launch admission share this short lock. A poll can probe the
    # worker locks without making a new launch fail with artificial contention.
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (ROOT / 'receipts.lock').open('ab') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def active_deployment():
    try:
        with deploy_lock():
            return None
    except Refusal:
        return pointer('latest')


def lock_busy(name):
    try:
        with (ROOT / name).open('rb') as lock:
            fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
    except FileNotFoundError:
        return False
    except BlockingIOError:
        return True
    return False


def active_qualification():
    return pointer('qualifying') if lock_busy('qualification.lock') else None


def remote_heads():
    # One git request instead of paging the REST API: unauthenticated API calls
    # share a 60/hour budget per address and two checks per deploy exhausted it.
    listing = run(['git', '-c', 'core.hooksPath=/dev/null', '-c', 'http.followRedirects=false',
                   'ls-remote', '--heads', REPO, 'refs/heads/codex/*', 'refs/heads/staging/*'],
                  output=True, timeout=60)
    heads = []
    for line in listing.splitlines():
        sha, _, ref = line.partition('\t')
        if not ref.startswith('refs/heads/'):
            raise Refusal('unexpected git ls-remote response')
        heads.append((ref.removeprefix('refs/heads/'), sha))
    return heads


def qualify(sha):
    if not any(name.startswith(('codex/', 'staging/')) and head == sha
               for name, head in remote_heads()):
        raise Refusal('source must be the current head of a codex/ or staging/ branch')


def git(directory, *args):
    return run(['git', '-c', 'core.hooksPath=/dev/null', '-c', 'http.followRedirects=false',
                *args], cwd=directory, output=True).strip()


def source(sha):
    parent = ROOT / 'src'
    parent.mkdir(exist_ok=True)
    directory = parent / sha
    if not directory.exists():
        with tempfile.TemporaryDirectory(prefix='.fetch-', dir=parent) as temporary:
            checkout = Path(temporary)
            git(checkout, 'init', '--quiet', '--template=')
            git(checkout, 'fetch', '--quiet', '--depth=1', '--no-tags', REPO, sha)
            git(checkout, 'checkout', '--quiet', '--detach', 'FETCH_HEAD')
            verify_checkout(checkout, sha)
            checkout.rename(directory)
    verify_checkout(directory, sha)
    return directory


def verify_checkout(directory, sha):
    if directory.is_symlink() or git(directory, 'rev-parse', 'HEAD') != sha:
        raise Refusal('source identity differs')
    if git(directory, 'status', '--porcelain', '--untracked-files=all', '--ignored=matching'):
        raise Refusal('source checkout is dirty')


def build_context(directory, pg=False, browser=True):
    portal = directory / 'portal-rs'
    e2e = portal / 'e2e'
    lock = e2e / 'package-lock.json'
    cargo_lock = portal / 'Cargo.lock'
    contracts = directory / 'docs/contracts'
    hunt_journal = contracts / HUNT_JOURNAL_CONTRACT
    architecture = directory / 'docs/architecture'
    bazaar_lifecycle = architecture / 'BAZAAR_LIFECYCLE_STATE_TABLE.md'
    paths = [portal, cargo_lock]
    if browser:
        paths += [e2e, lock, e2e / 'package.json', contracts / 'fixtures', hunt_journal]
    if browser or pg:
        paths += [directory / 'docs', contracts]
    if pg:
        paths += [architecture, bazaar_lifecycle, directory / 'deploy', directory / 'deploy/oracle']
    if any(path.is_symlink() for path in paths):
        raise Refusal('staging build inputs must be within the checkout')
    if pg and not bazaar_lifecycle.is_file():
        raise Refusal('staging Bazaar lifecycle table is missing')
    if browser:
        if not hunt_journal.is_file():
            raise Refusal('staging hunt journal contract is missing')
        packages = json.loads(lock.read_text())['packages']
        if packages['node_modules/@playwright/test']['version'] != PLAYWRIGHT_VERSION:
            raise Refusal('Playwright lockfile and installed browser image versions differ')
        if any(not package.get('resolved', '').startswith('https://registry.npmjs.org/')
               for name, package in packages.items() if name):
            raise Refusal('staging npm dependencies must use the public npm registry')
    for package in tomllib.loads(cargo_lock.read_text())['package']:
        source = package.get('source', CARGO_REGISTRY)
        if source == CARGO_REGISTRY:
            continue
        if source == ASKAMA_PATCH_SOURCE and package.get('name') in ASKAMA_PATCH_PACKAGES:
            continue
        raise Refusal('staging Cargo dependencies must use crates.io or the pinned Askama patch')


@functools.cache
def host_architecture():
    """The Docker server's own architecture: images are built and run natively."""
    architecture = run(['docker', 'version', '--format', '{{.Server.Arch}}'], output=True).strip()
    if architecture not in ('arm64', 'amd64'):
        raise Refusal('staging requires an arm64 or amd64 Docker host')
    return architecture


def host_capacity():
    return map(int, run(['docker', 'info', '--format', '{{.NCPU}} {{.MemTotal}}'],
                        output=True).split())


def require_capacity():
    # One test container at a time, alongside the serving stack.
    cpus, memory = host_capacity()
    if cpus < 4 or memory < 10 * 1024**3:
        raise Refusal('staging requires at least 4 CPUs and 10 GiB of host memory')


def image_tag(sha, target='runtime'):
    suffix = '' if target == 'runtime' else f'-{target}'
    return f'{PROJECT}:{sha[:8]}{suffix}-{host_architecture()}'


def verify_image(image, sha):
    info, = json.loads(run(['docker', 'image', 'inspect', image], output=True))
    if info['Architecture'] != host_architecture() or (info['Config']['Labels'] or {}).get(REVISION) != sha:
        raise Refusal('staging image provenance differs')
    return info


def recipe_digest():
    return hashlib.sha256((ROOT / 'staging.Dockerfile').read_bytes()).hexdigest()


def verify_build(directory, sha):
    """Refuse unless the serving tag still names the image this deploy built."""
    try:
        evidence = json.loads((directory / BUILD_EVIDENCE).read_text())
        # A published image was not built from this host's recipe.
        published = isinstance(evidence, dict) and evidence.get('source') == PORTAL_IMAGE
        recipe = None if published else recipe_digest()
    except (OSError, ValueError):
        raise Refusal('staging build evidence is missing or unreadable') from None
    try:
        info = verify_image(image_tag(sha), sha)
        origin = ({'source': PORTAL_IMAGE, 'repo_digest': evidence.get('repo_digest')} if published
                  else {'recipe_sha256': info['Config']['Labels'].get(RECIPE)})
        image = {'source_sha': sha, **origin, 'image_id': info['Id']}
    except Refusal:
        raise
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        raise Refusal('staging image could not be inspected') from None
    if image != evidence or not published and image['recipe_sha256'] != recipe:
        raise Refusal('staging image differs from its build evidence')


def use_published_image(repository, sha):
    """Serves the published image of sha. False when there is none to check."""
    run_directory = ROOT / 'run' / sha
    reference = f'{repository}:{sha}'
    try:
        pulled = run(['docker', 'pull', reference], check=False, timeout=PULL_TIMEOUT).returncode == 0
    except subprocess.TimeoutExpired:
        pulled = False
    # An operator who is logged in to the registry can have pulled it earlier.
    found = run(['docker', 'image', 'inspect', reference], check=False, output=True)
    if found.returncode:
        write(run_directory / PORTAL_IMAGE_STATUS,
              'Published portal image unavailable, building on this host\n')
        return False
    info, = json.loads(found.stdout)
    if (info['Os'] != 'linux' or info['Architecture'] != host_architecture()
            or (info['Config']['Labels'] or {}).get(REVISION) != sha):
        raise Refusal('published portal image provenance differs')
    try:
        check_image(info['Id'])
    except subprocess.SubprocessError:
        raise Refusal('published portal image failed check-image') from None
    run(['docker', 'tag', info['Id'], image_tag(sha)])
    digest = next((item for item in info.get('RepoDigests') or []
                   if item.startswith(f'{repository}@sha256:')), None)
    write(run_directory / BUILD_EVIDENCE, json.dumps(
        {'source_sha': sha, 'source': repository, 'repo_digest': digest, 'image_id': info['Id']}) + '\n')
    local = '' if pulled else ' (pull failed, local copy used)'
    write(run_directory / PORTAL_IMAGE_STATUS, f'Portal image taken from {repository}{local}\n')
    return True


def build(directory, sha, target):
    if target == 'runtime':
        (ROOT / 'run' / sha / PORTAL_IMAGE_STATUS).unlink(missing_ok=True)
        repository = host_portal_image()
        if repository and use_published_image(repository, sha):
            return
    portal = directory / 'portal-rs'
    image = image_tag(sha, target)
    recipe = recipe_digest()
    args = ['docker', 'build', '--platform', f'linux/{host_architecture()}', '--target', target,
            '--build-arg', 'CARGO_BUILD_JOBS=2', '--build-arg', f'OTERYN_BUILD_COMMIT={sha}',
            '--label', f'{REVISION}={sha}', '--label', f'{RECIPE}={recipe}',
            '-f', str(ROOT / 'staging.Dockerfile'), '-t', image]
    if target in ('browser', 'builder'):
        args += ['--build-context', f'e2e={portal / "e2e"}',
                 '--build-context', f'contracts={directory / "docs/contracts"}']
    if target == 'builder':
        args += ['--build-context', f'architecture={directory / "docs/architecture"}',
                 '--build-context', f'oracle={directory / "deploy/oracle"}']
    run([*args, str(portal)], timeout=7200)
    info = verify_image(image, sha)
    if target == 'runtime':
        check_image(image)
        write(ROOT / 'run' / sha / BUILD_EVIDENCE, json.dumps(
            {'source_sha': sha, 'recipe_sha256': recipe, 'image_id': info['Id']}) + '\n')


def check_image(image):
    run(['docker', 'run', '--rm', '--network', 'none', '--read-only',
         '--cap-drop', 'ALL', '--security-opt', 'no-new-privileges:true',
         '--cpus', '0.3', '--memory', '512m', image, 'check-image'], timeout=120)


def browser_preflight(sha):
    # Import the same base config Playwright uses, inside the verified browser image.
    probe = """
const { default: config } = await import('./playwright.config.mjs');
const { validateCapture } = await import('./ledger/capture.mjs');
const capture = validateCapture(config.metadata?.ledger);
process.exitCode = capture.revision === process.argv[1] ? 0 : 1;
"""
    name = f'{PROJECT}-qualification_browser_preflight'
    try:
        result = run(['docker', 'run', '--rm', '--name', name, '--pull=never',
                      '--network', 'none', '--read-only', '--user', '10001:10001',
                      '--cap-drop', 'ALL', '--security-opt', 'no-new-privileges:true',
                      '--cpus', '0.3', '--memory', '512m', '--pids-limit', '64',
                      '--tmpfs', '/tmp:size=16m,uid=10001,gid=10001,mode=0700',
                      '--env', 'HOME=/tmp', '--env', f'PORTAL_E2E_BINARY={STAGING_PORTAL}',
                      image_tag(sha, 'browser'), '--input-type=module', '-e', probe, sha],
                     check=False, timeout=60)
    except subprocess.TimeoutExpired:
        run(['docker', 'container', 'rm', '--force', name], check=False)
        raise Refusal('staging browser provenance check timed out') from None
    if result.returncode:
        raise Refusal('staging browser image cannot provide ledger provenance for the selected SHA')


def write(path, content):
    with tempfile.NamedTemporaryFile(mode='w', dir=path.parent, delete=False) as stream:
        stream.write(content)
        temporary = Path(stream.name)
    temporary.replace(path)


def env_file(directory, filename, values):
    write(directory / filename, ''.join(f'{key}={value}\n' for key, value in values.items()))


def tunnel_origin(name, default):
    path = ROOT / name
    if not path.exists():
        return default
    value = path.read_text().strip()
    if not PUBLIC_ORIGIN_RE.fullmatch(value):
        raise Refusal(f'{name} must be https://<hostname>')
    return value


def public_origin():
    return tunnel_origin('public-origin', ORIGIN)


def admin_origin(public):
    admin = tunnel_origin('admin-origin', None)
    if admin is not None and admin == public:
        raise Refusal('admin-origin must differ from public-origin')
    return admin


def tunnel_environment():
    path = ROOT / 'tunnel-token'
    try:
        info = path.lstat()
    except FileNotFoundError:
        return {}
    if (not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o600
            or (info.st_uid, info.st_gid) != (0, 0) or info.st_size == 0):
        raise Refusal('tunnel-token must be a nonempty root-owned regular file (0600)')
    if public_origin() == ORIGIN:
        raise Refusal('public-origin is required with tunnel-token')
    return {
        'COMPOSE_PROFILES': 'edge-tunnel',
        'STAGING_PROXY_MODE': 'cloudflare-tunnel',
        'STAGING_TUNNEL_TOKEN_FILE': str(path),
    }


def character_services_environment():
    name = 'character-services.env'
    refusal = f'{name} must be a nonempty root-owned regular file (0600)'
    try:
        fd = os.open(ROOT / name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return {}
    except OSError:
        raise Refusal(refusal) from None
    values = {}
    try:
        with os.fdopen(fd, encoding='utf-8') as stream:
            info = os.fstat(stream.fileno())
            if (not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o600
                    or (info.st_uid, info.st_gid) != (0, 0) or info.st_size == 0):
                raise Refusal(refusal)
            for number, line in enumerate(stream, 1):
                line = line.rstrip('\n')
                if not line.strip() or line.lstrip().startswith('#'):
                    continue
                key, separator, value = line.partition('=')
                if not separator or not re.fullmatch(r'[A-Za-z_][A-Za-z0-9_]*', key):
                    raise Refusal(f'{name}: expected KEY=VALUE on line {number}')
                if key not in CHARACTER_KEYS and key not in (*ADMIN_CONTROL_KEYS, *HOST_LIFECYCLE_KEYS):
                    raise Refusal(f'{name}: key {key} is not allowed')
                if key in values:
                    raise Refusal(f'{name}: duplicate key {key}')
                if not value.strip() or not value.isprintable():
                    raise Refusal(f'{name}: invalid value for {key}')
                values[key] = value
    except (OSError, UnicodeError):
        raise Refusal(f'{name} could not be read as UTF-8') from None
    if not values:
        raise Refusal(f'{name} must contain a character setting')
    return values


def character_bind(source, target, *, read_only=True):
    return {'type': 'bind', 'source': str(source), 'target': target,
            'read_only': read_only, 'bind': {'create_host_path': False}}


def require_character_keys(values, keys):
    for key in keys:
        if key not in values:
            raise Refusal(f'character-services.env: missing {key}')


def character_port(key, value, host):
    bind = re.fullmatch(re.escape(host) + r':([1-9][0-9]{0,4})', value)
    if not bind or not 1024 <= int(bind[1]) <= 65535:
        raise Refusal(f'character-services.env: invalid staging address for {key}')
    return bind[1]


def staging_character_metadata(path, key):
    try:
        return path.lstat()
    except OSError:
        raise Refusal(f'character-services mount unavailable for {key}') from None


def character_root_directory(name):
    directory = ROOT / name
    info = staging_character_metadata(directory, name)
    if (not stat.S_ISDIR(info.st_mode) or (info.st_uid, info.st_gid) != (0, 0)
            or info.st_mode & 0o022):
        raise Refusal(f'{name} must be root-owned without group or other write access')
    return directory


def character_mount_file(values, key, *, private):
    target = values[key]
    filename = target.removeprefix(CHARACTER_TLS_DIRECTORY + '/')
    if target == filename or not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9_.-]*', filename):
        raise Refusal(f'character-services.env: invalid container path for {key}')
    source = character_root_directory('character-services-tls') / filename
    info = staging_character_metadata(source, key)
    if not stat.S_ISREG(info.st_mode) or not info.st_size:
        raise Refusal(f'character-services mount must be nonempty and regular for {key}')
    if private:
        if info.st_uid != 10001 or stat.S_IMODE(info.st_mode) not in (0o400, 0o600):
            raise Refusal(f'{key} requires a file owned by UID 10001 with mode 0400 or 0600')
    elif info.st_mode & 0o022 or not info.st_mode & 0o004:
        raise Refusal(f'{key} requires a readable file without group or other write access')
    return character_bind(source, target)


def character_state_mount(name):
    path = character_root_directory('character-services-state') / name
    info = staging_character_metadata(path, name)
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != 10001 or stat.S_IMODE(info.st_mode) != 0o700:
        raise Refusal(f'character-services state directory {name} requires UID 10001 and mode 0700')
    return character_bind(path, f'{CHARACTER_STATE_DIRECTORY}/{name}', read_only=False)


def character_compose(values):
    internal_mounts = []
    public_mounts = []
    ports = []
    services = {}
    for bind, files, mounts in (
        (CHARACTER_TLS_BIND, CHARACTER_TLS_FILES, internal_mounts),
        (NATIVE_TLS_BIND, NATIVE_TLS_FILES, public_mounts),
    ):
        keys = (bind, *files)
        if any(key in values for key in keys):
            require_character_keys(values, keys)
            ports.append(character_port(bind, values[bind], '0.0.0.0'))
            mounts.extend(character_mount_file(values, key, private=key.endswith('_KEY_FILE'))
                          for key in files)

    issuer = values.get('PORTAL_NATIVE_ADMISSION_BIND', '127.0.0.1:8091')
    issuer_port = character_port('PORTAL_NATIVE_ADMISSION_BIND', issuer, '127.0.0.1')
    if values.get('GATEWAY_NATIVE_LOGIN_ENABLED') == 'true':
        require_character_keys(values, (GATEWAY_BIND, GATEWAY_TOKEN, GATEWAY_HASH, 'OTERYN_PLATFORM_BASE_URL'))
        if issuer_port == '8082':
            raise Refusal('PORTAL_NATIVE_ADMISSION_BIND overlaps the gateway release listener')
        if values['OTERYN_PLATFORM_BASE_URL'] != f'http://{issuer}':
            raise Refusal('OTERYN_PLATFORM_BASE_URL must address the loopback admission listener')
        ports.append(character_port(GATEWAY_BIND, values[GATEWAY_BIND], '0.0.0.0'))
        services['staging-gateway'] = {'volumes': [character_mount_file(values, GATEWAY_TOKEN, private=True)]}
    if GATEWAY_HASH in values:
        public_mounts.append(character_mount_file(values, GATEWAY_HASH, private=True))
    if WRAPPING_KEY in values:
        public_mounts.append(character_mount_file(values, WRAPPING_KEY, private=True))
    if CUSTODY in values:
        expected = f'{CHARACTER_STATE_DIRECTORY}/custody/'
        if not values[CUSTODY].startswith(expected) or not re.fullmatch(
                r'[A-Za-z0-9][A-Za-z0-9_.-]*', values[CUSTODY].removeprefix(expected)):
            raise Refusal(f'character-services.env: invalid container path for {CUSTODY}')
        public_mounts.append(character_state_mount('custody'))
    if WITNESS in values:
        if values[WITNESS] != f'{CHARACTER_STATE_DIRECTORY}/witness':
            raise Refusal(f'character-services.env: invalid container path for {WITNESS}')
        public_mounts.append(character_state_mount('witness'))

    if len(set(ports)) != len(ports) or {'8080', '8082', '18080', issuer_port} & set(ports):
        raise Refusal('character-services listener ports must be distinct from each other and staging listeners')
    if internal_mounts:
        services['portal'] = {'volumes': internal_mounts}
    if public_mounts or internal_mounts:
        # Only portal-public owns the gateway issuer and its exclusive custody lock.
        public = internal_mounts + public_mounts
        targets = [mount['target'] for mount in public]
        if 'staging-gateway' in services:
            targets.append(values[GATEWAY_TOKEN])
        if len(set(targets)) != len(targets):
            raise Refusal('character-services mount paths must be distinct')
        services['portal-public'] = {'volumes': public}
        services.setdefault('portal', {})['environment'] = {
            'PORTAL_NATIVE_ADMISSIONS_ENABLED': 'false',
            'OTERYN_NATIVE_TLS_BIND': '', 'OTERYN_NATIVE_TLS_CERT_FILE': '', 'OTERYN_NATIVE_TLS_KEY_FILE': '',
            NATIVE_TLS_HOST: '',
        }
    if ports:
        services['character-services'] = {
            'ports': [f'127.0.0.1:{port}:{port}' for port in ports],
            'environment': {'STAGING_CHARACTER_SERVICES_PORTS': ','.join(ports)},
        }
    game_lcfa = (values.get('OTERYN_LCFA_ENABLED', 'true') == 'true'
                 and 'PORTAL_LCFA_INTERNAL_IDENTITY' in values)
    if game_lcfa:
        require_character_keys(values, ('OTERYN_LCFA_SOURCE_AUTHORITY', CHARACTER_TLS_BIND))
        if values['OTERYN_LCFA_SOURCE_AUTHORITY'] == 'staging-sample':
            raise Refusal('OTERYN_LCFA_SOURCE_AUTHORITY must differ from the staging sample authority')
    return {'services': services, 'x-game-lcfa': game_lcfa} if services or game_lcfa else {}


def require_test_host(setting, where=HOST_FILE):
    if os.path.lexists(PRODUCTION_STATE):
        raise Refusal(f'{where}: {setting} is for a test host, this is the production host')


def edge_attachment(values, listener):
    """Adds the listener relay, and nothing else, to the test host's edge network."""
    require_test_host('edge')
    require_character_keys(values, (GATEWAY_BIND, *CHARACTER_TLS_FILES))
    if 'staging-gateway' not in listener['services'] or values[GATEWAY_BIND] != EDGE_GATEWAY_BIND:
        raise Refusal(f'character-services.env: edge needs the gateway login on {GATEWAY_BIND}={EDGE_GATEWAY_BIND}')
    # The edge can relay this listener, so it must answer its own name only.
    if NATIVE_TLS_BIND in values:
        require_character_keys(values, (NATIVE_TLS_HOST,))
    # Compose would report a missing network only after the teardown.
    network = run(['docker', 'network', 'inspect', '--format',
                   '{{range .IPAM.Config}}{{.Subnet}} {{end}}', EDGE_NETWORK], output=True, check=False)
    if network.returncode or EDGE_SUBNET not in network.stdout.decode('utf-8', errors='replace').split():
        raise Refusal(f'{HOST_FILE}: edge needs the Docker network {EDGE_NETWORK} with subnet {EDGE_SUBNET}')
    # Game verifies this name, so take it from the certificate itself.
    certificate = character_mount_file(values, CHARACTER_TLS_FILES[0], private=False)['source']
    names = run(['openssl', 'x509', '-in', certificate, '-noout', '-ext', 'subjectAltName'],
                output=True, check=False)
    lines = names.stdout.decode('utf-8', errors='replace').splitlines()[1:]
    name = lines[0].strip().removeprefix('DNS:') if len(lines) == 1 else ''
    # A name without a dot could hide a service of the stack from the relay.
    if names.returncode or '.' not in name or name != name.lower() or not valid_dns_san(name):
        raise Refusal(f'{CHARACTER_TLS_FILES[0]} must carry exactly one lower-case DNS name with a dot for edge')
    relay = listener['services']['character-services']
    relay['networks'] = {
        'net': {'ipv4_address': EDGE_RELAY_NET_ADDRESS},
        'edge': {'ipv4_address': EDGE_RELAY_ADDRESS, 'aliases': [EDGE_UPSTREAM, name]},
    }
    relay['command'] = [EDGE_RELAY]
    # The relay refuses host loopback on this port, so do not publish it there.
    port = EDGE_GATEWAY_BIND.rpartition(':')[2]
    relay['ports'].remove(f'127.0.0.1:{port}:{port}')
    listener['services']['staging-gateway']['environment'] = {'GATEWAY_TRUSTED_PROXIES': EDGE_RELAY_NET_ADDRESS}
    listener.setdefault('networks', {})['edge'] = {'external': True, 'name': EDGE_NETWORK}


def host_tunnel(listener):
    """Opens portal-public to the cloudflared process that already runs on the host."""
    require_test_host('tunnel')
    if os.path.lexists(ROOT / 'tunnel-token'):
        raise Refusal(f'{HOST_FILE}: tunnel must not be set together with the file tunnel-token')
    public = public_origin()
    if public == ORIGIN or not admin_origin(public):
        raise Refusal(f'{HOST_FILE}: tunnel needs public-origin and admin-origin')
    portal = listener.setdefault('services', {}).setdefault('portal-public', {})
    portal['networks'] = {'tunnel': {'ipv4_address': TUNNEL_PORTAL_ADDRESS}}
    portal['environment'] = {
        'OTERYN_TRUSTED_PROXY_MODE': 'cloudflare-tunnel',
        'OTERYN_TRUSTED_TUNNEL_PEER': TUNNEL_HOST_ADDRESS,
        # The names are public, so every page says that this is a test server.
        'OTERYN_TEST_SERVER_NOTICE': 'true',
    }
    listener.setdefault('networks', {})['tunnel'] = {
        'ipam': {'config': [{'subnet': TUNNEL_SUBNET, 'gateway': TUNNEL_HOST_ADDRESS}]},
        # An isolated network has no address on the host, so no host process can
        # reach it. The network stays internal: nothing is routed in or out.
        'driver_opts': {'com.docker.network.bridge.gateway_mode_ipv4': 'nat'},
    }


def valid_dns_san(value):
    # The portal's rule for a client certificate identity.
    return len(value) <= 253 and all(
        re.fullmatch(r'[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?', label)
        for label in value.split('.'))


def distinct_members(pairs):
    # json.loads keeps the last duplicate; the portal refuses the whole map.
    members = dict(pairs)
    if len(members) != len(pairs):
        raise ValueError('duplicate member')
    return members


def character_identities(values):
    """Yields each peer identity in the host file with the key that holds it."""
    for key, value in values.items():
        if key.endswith('_IDENTITY'):
            yield key, value
        elif key.endswith('_IDENTITIES'):
            try:
                grants = json.loads(value, object_pairs_hook=distinct_members)
            except (ValueError, RecursionError):
                grants = None
            if not isinstance(grants, dict):
                raise Refusal(f'character-services.env: {key} must be a JSON object without duplicate names')
            if key == COMMAND_IDENTITIES and any(
                    grant != [] or len(identity) > 128 or identity != identity.lower()
                    for identity, grant in grants.items()):
                raise Refusal(f'character-services.env: {key} needs lowercase names of at most '
                              '128 characters, each with [] as its value')
            for identity in grants:
                yield key, identity


def require_distinct_identities(values, others=()):
    # One wrong or shared identity switches off every internal route.
    seen = {}
    for key, identity in (*character_identities(values), *others):
        if not valid_dns_san(identity):
            raise Refusal(f'character-services.env: each identity in {key} must be one DNS name')
        if identity.lower() in seen:
            raise Refusal(f'character-services.env: {key} repeats an identity of {seen[identity.lower()]}')
        seen[identity.lower()] = key


def require_authority(values, key):
    """The portal's `authority_valid` rule; it rejects anything else without a clear error."""
    if not re.fullmatch(r'[A-Za-z0-9._:/-]{1,128}', values[key]):
        raise Refusal(f'character-services.env: invalid value for {key}')


def require_oauth_clients(values):
    """The portal finishes a game login only for a canonical RFC 4122 UUID client id.
    Returns the distinct ids of an enabled login."""
    raw = values.get('PORTAL_OAUTH_CONFIG')
    if raw is None:
        return []
    try:
        config = json.loads(raw)
        identifiers = [client['client_id'] for client in config.get('clients', [])]
        valid = all(canonical_uuid(value) and uuid.UUID(value).version in range(1, 9)
                    for value in identifiers)
    except (ValueError, AttributeError, KeyError, TypeError):
        valid = False
    if not valid:
        raise Refusal('character-services.env: PORTAL_OAUTH_CONFIG needs JSON clients whose '
                      'client_id is a lowercase RFC 4122 UUID, version 1 to 8')
    return list(dict.fromkeys(identifiers)) if config.get('enabled') is True else []


def commerce_provider(directory, test_host, staff_host):
    """Writes a new test payment provider key and its overlay, or removes both."""
    overlay, path = directory / COMMERCE_COMPOSE, directory / COMMERCE_KEY
    overlay.unlink(missing_ok=True)
    path.unlink(missing_ok=True)
    if not test_host:
        return []
    key = random_hex_key()
    write(path, key)
    # The portal reads it as its own user and refuses a wider mode.
    path.chmod(0o400)
    if os.geteuid() == 0:
        os.chown(path, 10001, 10001)
    service = {'secrets': [COMMERCE_KEY], 'environment': {
        'OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE': f'/run/secrets/{COMMERCE_KEY}'}}
    write(overlay, json.dumps({'secrets': {COMMERCE_KEY: {'file': f'./{COMMERCE_KEY}'}},
                               'services': {'portal': service,
                                            **({'portal-public': service} if staff_host else {})}}) + '\n')
    return [key]


def require_character_creation(values):
    """Refuses creation switches that portal-rs would silently leave unavailable."""
    create, web = 'OTERYN_CHARACTER_COMMAND_CREATE_ENABLED', 'OTERYN_CHARACTER_CREATE_WEB_ENABLED'
    vocationless = 'OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED'
    for key in (create, web, vocationless):
        if values.get(key, 'false') not in ('true', 'false'):
            raise Refusal(f'character-services.env: {key} must be true or false')
    if values.get(vocationless) == 'true' and values.get(create) != 'true':
        raise Refusal(f'character-services.env: {vocationless} needs {create}')
    if 'true' not in (values.get(create), values.get(web)):
        return
    authorities = ('OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY',
                   'PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY')
    require_character_keys(values, (
        *authorities, COMMAND_IDENTITIES, CHARACTER_TLS_BIND, *CHARACTER_TLS_FILES,
        'PORTAL_LCFA_INTERNAL_IDENTITY', 'OTERYN_LCFA_SOURCE_AUTHORITY'))
    switches = ['OTERYN_CHARACTER_COMMANDS_ENABLED', 'PORTAL_CHARACTER_COMMANDS_ENABLED']
    if values.get(web) == 'true':
        switches.append(create)
    for key in switches:
        if values.get(key) != 'true':
            raise Refusal(f'character-services.env: {key} must be on for character creation')
    if values.get('OTERYN_LCFA_ENABLED', 'true') != 'true':
        raise Refusal('character-services.env: OTERYN_LCFA_ENABLED must be on for character creation')
    for key in (*authorities, 'OTERYN_LCFA_SOURCE_AUTHORITY'):
        require_authority(values, key)
    if values[authorities[0]] != values[authorities[1]]:
        raise Refusal(f'character-services.env: {authorities[0]} and {authorities[1]} must be equal')
    require_distinct_identities(values)
    if not json.loads(values[COMMAND_IDENTITIES]):
        raise Refusal(f'character-services.env: {COMMAND_IDENTITIES} needs at least one identity')


def admin_refusal(key, problem):
    return Refusal(f'character-services.env: {key} {problem}')


def current_window(not_before, not_after):
    # The portal's half-open validity window: not_before <= now < not_after.
    return (type(not_before) is int and type(not_after) is int
            and 0 <= not_before <= time.time() < not_after < 2**63)


def closed_object(value, members):
    return isinstance(value, dict) and set(value) == set(members)


def canonical_uuid(value):
    try:
        return isinstance(value, str) and str(uuid.UUID(value)) == value
    except ValueError:
        return False


def ed25519_public_key(raw):
    """True for a canonical point of edwards25519 that is not of small order."""
    p = 2**255 - 19
    d = -121665 * pow(121666, -1, p) % p
    encoded = int.from_bytes(raw, 'little')
    y, sign = encoded & (2**255 - 1), encoded >> 255
    if len(raw) != 32 or y >= p:
        return False
    square = (y * y - 1) * pow(d * y * y + 1, -1, p) % p
    x = pow(square, (p + 3) // 8, p)
    if x * x % p != square:
        x = x * pow(2, (p - 1) // 4, p) % p
    if x * x % p != square or (x == 0 and sign):
        return False
    if x & 1 != sign:
        x = p - x
    # A small-order point vanishes when multiplied by the cofactor 8.
    for _ in range(3):
        product = d * x * x * y * y % p
        x, y = (2 * x * y * pow(1 + product, -1, p) % p,
                (y * y + x * x) * pow(1 - product, -1, p) % p)
    return (x, y) != (0, 1)


def require_admin_agent(agent):
    """One entry of the agents array, as portal-rs reads it; its identity is a DNS SAN only."""
    if not closed_object(agent, ('cn', 'identity', 'allowed_worlds', 'allowed_nodes', 'result_key')):
        raise admin_refusal(ADMIN_AGENTS, 'needs exactly cn, identity, allowed_worlds, allowed_nodes '
                            'and result_key in each agent')
    if not isinstance(agent['cn'], str) or not re.fullmatch(
            r'oteryn-admin-agent/[A-Za-z0-9_.-]{1,128}', agent['cn']):
        raise admin_refusal(ADMIN_AGENTS, 'needs cn as oteryn-admin-agent/<agent_id>')
    identity = agent['identity']
    if (not closed_object(identity, ('san',)) or not isinstance(identity['san'], str)
            or not valid_dns_san(identity['san'])):
        raise admin_refusal(ADMIN_AGENTS, 'needs identity as {"san": "<one DNS name>"}')
    worlds, nodes = agent['allowed_worlds'], agent['allowed_nodes']
    if not isinstance(worlds, list) or not all(map(canonical_uuid, worlds)):
        raise admin_refusal(ADMIN_AGENTS, 'needs allowed_worlds as an array of lowercase UUIDs')
    if not isinstance(nodes, list) or not all(isinstance(node, str) and node for node in nodes):
        raise admin_refusal(ADMIN_AGENTS, 'needs allowed_nodes as an array of node identifiers')
    result = agent['result_key']
    if not closed_object(result, ('public_key', 'not_before', 'not_after')):
        raise admin_refusal(ADMIN_AGENTS, 'needs result_key with public_key, not_before and not_after')
    # 32 bytes as unpadded base64url; the last character carries four bits.
    if not isinstance(result['public_key'], str) or not re.fullmatch(
            r'[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]', result['public_key']):
        raise admin_refusal(ADMIN_AGENTS, 'needs a 32-byte unpadded base64url public_key')
    if not ed25519_public_key(base64.urlsafe_b64decode(result['public_key'] + '=')):
        raise admin_refusal(ADMIN_AGENTS, 'needs result_key.public_key as an Ed25519 public key; '
                            'this is not a usable curve point')
    if not current_window(result['not_before'], result['not_after']):
        raise admin_refusal(ADMIN_AGENTS, 'needs a current result_key window in Unix seconds')


def require_admin_agents(raw):
    """Returns the SAN of every configured agent."""
    try:
        agents = json.loads(raw, object_pairs_hook=distinct_members)
    except (ValueError, RecursionError):
        agents = None
    if not isinstance(agents, list) or not agents:
        raise admin_refusal(ADMIN_AGENTS, 'must be a nonempty JSON array without duplicate names')
    for agent in agents:
        require_admin_agent(agent)
    if len({agent['cn'] for agent in agents}) != len(agents):
        raise admin_refusal(ADMIN_AGENTS, 'repeats a cn')
    return [agent['identity']['san'] for agent in agents]


def require_admin_operations(raw):
    # The shape here; require_known_operations checks the names against the catalogue.
    try:
        names = json.loads(raw)
    except (ValueError, RecursionError):
        names = None
    if (not isinstance(names, list)
            or not all(isinstance(name, str) and re.fullmatch(r'[a-z0-9_]+(\.[a-z0-9_]+)+', name)
                       for name in names)
            or len(set(names)) != len(names)):
        raise admin_refusal(ADMIN_OPERATIONS, 'must be a JSON array of distinct operation names')


def admin_operation_names(source):
    """The names the portal allows, read from its catalogue source (catalog.rs)."""
    def block(name):
        found = re.search(rf'pub const {name}: &\[GameOperation\] = game_operations! \{{(.*?)\n\}};',
                          source, re.S)
        return re.findall(r'"([a-z0-9_.]+)", ([0-9]),', found[1]) if found else []

    game, gpo = block('GAME_OPERATIONS'), block('GPO_OPERATIONS')
    staff = re.findall(r'Self::\w+ => "(staff\.[a-z_]+)"', source)
    if not game or not gpo or not staff:
        raise Refusal(f'{ADMIN_CATALOG} of this build cannot be read for {ADMIN_OPERATIONS}')
    return {name for name, phase in game if phase in ('2', '3')} | {name for name, _ in gpo} | set(staff)


def require_known_operations(directory, checkout, sha):
    """Refuses, before the teardown, an operation name the portal would stop on."""
    overlay = directory / CHARACTER_COMPOSE
    if not overlay.exists():
        return
    environment = json.loads(overlay.read_text())['services'].get('portal-public', {}).get('environment', {})
    raw = environment.get(ADMIN_OPERATIONS)
    if raw is None:
        return
    known = admin_operation_names(git(checkout, 'show', f'{sha}:{ADMIN_CATALOG}'))
    unknown = [name for name in json.loads(raw) if name not in known]
    if unknown:
        raise admin_refusal(ADMIN_OPERATIONS, f'names operations this build does not have: {", ".join(unknown)}')


def require_catalog_build(directory, checkout, sha):
    """Refuses, before the teardown, a push that the build would not serve."""
    overlay = directory / CHARACTER_COMPOSE
    if not overlay.exists():
        return
    environment = json.loads(overlay.read_text())['services'].get('portal-public', {}).get('environment', {})
    if environment.get(CATALOG_PUSH) != 'true':
        return
    try:
        source = git(checkout, 'show', f'{sha}:{CATALOG_SOURCE}')
    except subprocess.CalledProcessError:
        source = ''
    if CATALOG_PUSH not in source:
        raise Refusal(f'character-services.env: {CATALOG_PUSH} is true, but this build has no world '
                      'catalogue push; turn it off or deploy a build that has it')


def admin_control(control, character, listener):
    """Adds the admin-agent transport to the staff portal, and only its flag to the worker."""
    enabled = control.get(ADMIN_CONTROL, 'false')
    if enabled not in ('true', 'false'):
        raise admin_refusal(ADMIN_CONTROL, 'must be true or false')
    if enabled == 'false':
        return []
    require_test_host(ADMIN_CONTROL, 'character-services.env')
    require_character_keys(control, ADMIN_CONTROL_KEYS)
    require_character_keys(character, (CHARACTER_TLS_BIND, *CHARACTER_TLS_FILES))
    # The portal mounts the agent routes only where the staff panel is on.
    if not admin_origin(public_origin()):
        raise admin_refusal(ADMIN_CONTROL, 'needs the staff panel: the file admin-origin')
    sans = require_admin_agents(control[ADMIN_AGENTS])
    require_distinct_identities(character, [(ADMIN_AGENTS, san) for san in sans])
    if not re.fullmatch(r'platform-admin-signer-[0-9]+', control[ADMIN_SIGNER_ID]):
        raise admin_refusal(ADMIN_SIGNER_ID, 'must be platform-admin-signer-<number>')
    window = []
    for key in (ADMIN_SIGNER_NOT_BEFORE, ADMIN_SIGNER_NOT_AFTER):
        if not re.fullmatch(r'[0-9]{1,12}', control[key]):
            raise admin_refusal(key, 'must be Unix seconds')
        window.append(int(control[key]))
    if not current_window(*window):
        raise admin_refusal(ADMIN_SIGNER_NOT_AFTER, 'and _NOT_BEFORE need a current signer window')
    require_admin_operations(control[ADMIN_OPERATIONS])
    if control[ADMIN_CATALOG_READS] not in ('true', 'false'):
        raise admin_refusal(ADMIN_CATALOG_READS, 'must be true or false')
    if not re.fullmatch(r'[1-9][0-9]{0,8}', control[ADMIN_LOST_AFTER]):
        raise admin_refusal(ADMIN_LOST_AFTER, 'must be positive whole seconds')
    mount = character_mount_file(control, ADMIN_SIGNER_FILE, private=True)
    # The portal reads a raw seed. Its size comes from metadata; it is never opened here.
    if staging_character_metadata(Path(mount['source']), ADMIN_SIGNER_FILE).st_size != 32:
        raise admin_refusal(ADMIN_SIGNER_FILE, 'must hold a raw 32-byte Ed25519 seed')
    services = listener['services']
    portal = services['portal-public']
    if mount['target'] in [other['target'] for other in portal['volumes']]:
        raise Refusal('character-services mount paths must be distinct')
    portal['volumes'] = [*portal['volumes'], mount]
    # Compose interpolates "$" in an overlay.
    portal.setdefault('environment', {}).update(
        {key: value.replace('$', '$$') for key, value in control.items()})
    # Account flags from integrity rules need control, so they switch on with it.
    portal['environment'][INTEGRITY_FLAGS] = 'true'
    services.setdefault('worker', {}).setdefault('environment', {}).update(
        {ADMIN_CONTROL: 'true', INTEGRITY_FLAGS: 'true'})
    return sans


def require_flags(values, keys):
    for key in keys:
        if values.get(key, 'false') not in ('true', 'false'):
            raise Refusal(f'character-services.env: {key} must be true or false')


def require_public_projections(values, sample):
    """Refuses a projection setting the portal would ignore or leave unavailable."""
    present = [key for key in PROJECTION_KEYS if key in values]
    if not present:
        return
    if sample:
        # The sample feed owns the projections; a second authority would mix with it.
        raise Refusal(f'character-services.env: {present[0]} needs sample_data false in {HOST_FILE}')
    flags = (*PROJECTION_INGEST_FLAGS, *PROJECTION_SERVING_FLAGS)
    require_flags(values, flags)
    on = [key for key in flags if values.get(key) == 'true']
    ingest = [key for key in on if key in PROJECTION_INGEST_FLAGS]
    if on or PROJECTIONS_SAN in values:
        if PROJECTIONS_AUTHORITY not in values:
            raise Refusal(f'character-services.env: {(on or [PROJECTIONS_SAN])[0]} needs {PROJECTIONS_AUTHORITY}')
    if PROJECTIONS_AUTHORITY in values:
        require_authority(values, PROJECTIONS_AUTHORITY)
    if ingest:
        require_character_keys(values, (PROJECTIONS_SAN,))
        if values.get(PROJECTIONS_ENABLED) == 'false':
            raise Refusal(f'character-services.env: {ingest[0]} needs {PROJECTIONS_ENABLED}')
    if PROJECTIONS_SAN in values:
        require_character_keys(values, (CHARACTER_TLS_BIND, *CHARACTER_TLS_FILES))
    rate = values.get(PROJECTIONS_RATE)
    if rate is not None and not (re.fullmatch(r'[1-9][0-9]{0,3}', rate) and int(rate) <= 6000):
        raise Refusal(f'character-services.env: {PROJECTIONS_RATE} must be from 1 to 6000')
    worlds = values.get(WORLD_DAILY_WORLDS)
    if worlds is not None:
        names = worlds.split(',')
        if (len(names) > 256 or len(set(names)) != len(names)
                or not all(canonical_uuid(name) and name[14] == '7' and name[19] in '89ab'
                           and not name.startswith(SAMPLE_WORLD_PREFIX) for name in names)):
            raise Refusal(f'character-services.env: {WORLD_DAILY_WORLDS} must list distinct real world '
                          'UUIDv7 ids, separated by commas')
    for key in ('PORTAL_WORLD_DAILY_INGEST_ENABLED', 'PORTAL_WORLD_DAILY_PUBLIC_ENABLED'):
        if key in on and worlds is None:
            raise Refusal(f'character-services.env: {key} needs {WORLD_DAILY_WORLDS}')
    for key in ('PORTAL_GUILDS_ENABLED', 'PORTAL_HOUSES_SERVING_ENABLED'):
        # The portal serves no guild, house or death page without the qualification.
        if key in on and 'PORTAL_G4_PUBLIC_SERVING_QUALIFIED' not in on:
            raise Refusal(f'character-services.env: {key} needs PORTAL_G4_PUBLIC_SERVING_QUALIFIED=true')
    for key in ('PORTAL_STATS_WATCHES_ENABLED', 'PORTAL_STATS_WATCHES_G4_QUALIFIED'):
        if key not in on:
            continue
        if 'PORTAL_DEATHS_V2_INGEST_ENABLED' not in on:
            raise Refusal(f'character-services.env: {key} needs PORTAL_DEATHS_V2_INGEST_ENABLED=true')
        if values.get('OTERYN_LCFA_ENABLED', 'true') != 'true':
            raise Refusal(f'character-services.env: {key} needs OTERYN_LCFA_ENABLED=true')
        require_character_keys(values, ('OTERYN_LCFA_SOURCE_AUTHORITY',))


def require_catalog_publishers(raw, allow_unallocated):
    """Returns the SAN and the worlds of every configured publisher."""
    members = ('publisher_id', 'san', 'worlds', 'authority_epoch', 'ruleset_id', 'content_profile_id')
    try:
        publishers = json.loads(raw, object_pairs_hook=distinct_members)
    except (ValueError, RecursionError):
        publishers = None

    def refuse(problem):
        raise Refusal(f'character-services.env: {CATALOG_PUBLISHERS} {problem}')

    def matches(value, pattern):
        return isinstance(value, str) and re.fullmatch(pattern, value) is not None

    if not isinstance(publishers, list) or not publishers:
        refuse('must be a nonempty JSON array without duplicate names')
    # The portal's catalogue rules: ids and epochs, then "name:name" keys.
    simple = r'[a-z0-9][a-z0-9._-]{0,127}'
    token = r'[a-z][a-z0-9._-]*'
    for publisher in publishers:
        if not closed_object(publisher, members):
            refuse(f'needs exactly {", ".join(members)} in each entry')
        if not matches(publisher['publisher_id'], simple):
            refuse('has an invalid publisher_id')
        san = publisher['san']
        if not isinstance(san, str) or not valid_dns_san(san) or san != san.lower():
            refuse('needs san as one lowercase DNS name')
        worlds = publisher['worlds']
        if (not isinstance(worlds, list) or not worlds or not all(map(canonical_uuid, worlds))
                or str(uuid.UUID(int=0)) in worlds):
            refuse('needs worlds as a nonempty array of lowercase UUIDs')
        if not matches(publisher['authority_epoch'], simple):
            refuse('has an invalid authority_epoch')
        if publisher['authority_epoch'] == 'preproduction-unallocated' and not allow_unallocated:
            refuse(f'has the unallocated authority_epoch, which needs {CATALOG_UNALLOCATED}=true')
        for key in ('ruleset_id', 'content_profile_id'):
            if not matches(publisher[key], f'{token}:{token}') or len(publisher[key]) > 2048:
                refuse(f'has an invalid {key}')
    for key, values in (('publisher_id', [entry['publisher_id'] for entry in publishers]),
                        ('san', [entry['san'] for entry in publishers]),
                        ('world', [world for entry in publishers for world in entry['worlds']])):
        if len(set(values)) != len(values):
            refuse(f'repeats a {key}')
    return ([entry['san'] for entry in publishers],
            {world: entry['authority_epoch'] for entry in publishers for world in entry['worlds']})


def require_catalog_push(catalog, character):
    """Returns (enabled, publisher SANs) of the world catalogue push."""
    require_flags(catalog, (CATALOG_PUSH, CATALOG_UNALLOCATED))
    enabled = catalog.get(CATALOG_PUSH) == 'true'
    if enabled:
        require_test_host(CATALOG_PUSH, 'character-services.env')
        require_character_keys(catalog, (CATALOG_PUBLISHERS, CATALOG_PRIMARY))
        require_character_keys(character, (CHARACTER_TLS_BIND, *CHARACTER_TLS_FILES))
    sans, worlds = [], {}
    if CATALOG_PUBLISHERS in catalog:
        sans, worlds = require_catalog_publishers(
            catalog[CATALOG_PUBLISHERS], catalog.get(CATALOG_UNALLOCATED) == 'true')
    if CATALOG_PRIMARY in catalog and catalog[CATALOG_PRIMARY] not in worlds:
        raise Refusal(f'character-services.env: {CATALOG_PRIMARY} must be a world of one {CATALOG_PUBLISHERS} entry')
    if enabled and worlds[catalog[CATALOG_PRIMARY]] == 'preproduction-unallocated':
        # The portal never activates it, so the publication would stay unavailable.
        raise Refusal(f'character-services.env: the {CATALOG_PRIMARY} publisher has the authority_epoch '
                      'preproduction-unallocated, which would keep the wiki at 503 for good; '
                      'set an allocated epoch')
    size = catalog.get(CATALOG_MAX_BYTES)
    if size is not None and not (re.fullmatch(r'[1-9][0-9]{0,8}', size) and int(size) <= CATALOG_MAX_LIMIT):
        raise Refusal(f'character-services.env: {CATALOG_MAX_BYTES} must be from 1 to {CATALOG_MAX_LIMIT}')
    return enabled, sans


def catalog_push(catalog, character, listener, agent_sans):
    """Adds the push settings to portal-public only, and only when push is on.
    Returns the peer identities that are not keys of the character file."""
    enabled, sans = require_catalog_push(catalog, character)
    others = [(ADMIN_AGENTS, san) for san in agent_sans]
    if PROJECTIONS_SAN in character:
        others.append((PROJECTIONS_SAN, character[PROJECTIONS_SAN]))
    others.extend((CATALOG_PUBLISHERS, san) for san in sans)
    if PROJECTIONS_SAN in character or sans:
        require_distinct_identities(character, others)
    if enabled:
        # Compose interpolates "$" in an overlay.
        listener['services']['portal-public'].setdefault('environment', {}).update(
            {key: value.replace('$', '$$') for key, value in catalog.items()} | {CATALOG_PUBLICATION: 'true'})
    return others


def host_lifecycle(lifecycle, character, listener, peers):
    """Adds the host lifecycle relay settings to the staff portal only. The portal
    answers 503, or refuses every internal route, without a clear error when one of
    them is missing or wrong, so refuse here."""
    enabled = lifecycle.get(HOST_ENABLED, 'false')
    if enabled not in ('true', 'false'):
        raise admin_refusal(HOST_ENABLED, 'must be true or false')
    if enabled == 'false':
        return
    require_test_host(HOST_ENABLED, 'character-services.env')
    require_character_keys(lifecycle, [key for key in HOST_LIFECYCLE_KEYS if key != HOST_TRANSITIONS])
    if lifecycle.get(HOST_TRANSITIONS, 'false') not in ('true', 'false'):
        raise admin_refusal(HOST_TRANSITIONS, 'must be true or false')
    require_character_keys(character, (CHARACTER_TLS_BIND, *CHARACTER_TLS_FILES))
    if not admin_origin(public_origin()):
        raise admin_refusal(HOST_ENABLED, 'needs the staff panel: the file admin-origin')
    require_distinct_identities(character, [*peers, (HOST_RELAY, lifecycle[HOST_RELAY])])
    for key in (HOST_ID, HOST_NODE_ID, HOST_OPS_KEY_ID, HOST_RECEIPT_KEY_ID):
        if not re.fullmatch(r'[A-Za-z0-9_-]{1,128}', lifecycle[key]):
            raise admin_refusal(key, 'must be 1 to 128 letters, digits, "_" or "-"')
    if lifecycle[HOST_OPS_KEY_ID].startswith('platform-admin-signer'):
        raise admin_refusal(HOST_OPS_KEY_ID, 'must not name the admin control signer')
    for keys in ((HOST_OPS_NOT_BEFORE, HOST_OPS_NOT_AFTER),
                 (HOST_RECEIPT_NOT_BEFORE, HOST_RECEIPT_NOT_AFTER)):
        for key in keys:
            if not re.fullmatch(r'[0-9]{1,12}', lifecycle[key]):
                raise admin_refusal(key, 'must be Unix seconds')
        if not current_window(*(int(lifecycle[key]) for key in keys)):
            raise admin_refusal(keys[1], 'and _NOT_BEFORE need a current key window')
    receipt = lifecycle[HOST_RECEIPT_KEY]
    if not (re.fullmatch(r'[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]', receipt)
            and ed25519_public_key(base64.urlsafe_b64decode(receipt + '='))):
        raise admin_refusal(HOST_RECEIPT_KEY, 'must be an Ed25519 public key as unpadded base64url')
    mount = character_mount_file(lifecycle, HOST_OPS_KEY_FILE, private=True)
    # A raw seed. Its size comes from metadata; it is never opened here.
    if staging_character_metadata(Path(mount['source']), HOST_OPS_KEY_FILE).st_size != 32:
        raise admin_refusal(HOST_OPS_KEY_FILE, 'must hold a raw 32-byte Ed25519 seed')
    portal = listener['services']['portal-public']
    if mount['target'] in [other['target'] for other in portal['volumes']]:
        raise Refusal('character-services mount paths must be distinct')
    portal['volumes'] = [*portal['volumes'], mount]
    # Compose interpolates "$" in an overlay.
    portal.setdefault('environment', {}).update(
        {key: value.replace('$', '$$') for key, value in lifecycle.items()})


def require_catalog_memory(limits):
    """A publication is held in memory; the default limit of portal-public is too small."""
    size = MEMORY_RE.fullmatch(limits.get('portal-public', {}).get('memory', ''))
    if not size or int(size[1]) * (1024 if size[2] == 'g' else 1) < CATALOG_MINIMUM_MEMORY_MB:
        raise Refusal(f'character-services.env: {CATALOG_PUSH} needs at least 1g for portal-public; set '
                      f'"limits": {{"portal-public": {{"cpus": 0.1, "memory": "1g"}}}} in {HOST_FILE}')


def store_kinds(values):
    if STORE_KINDS not in values:
        return STORE_DEFAULT_KINDS
    try:
        kinds = json.loads(values[STORE_KINDS])
    except ValueError:
        kinds = None
    if (not isinstance(kinds, list) or not kinds
            or any(kind not in STORE_ALLOWED_KINDS for kind in kinds)
            or len(set(kinds)) != len(kinds)):
        raise Refusal(f'character-services.env: {STORE_KINDS} must be a JSON list of distinct '
                      f'kinds from {", ".join(STORE_ALLOWED_KINDS)}')
    return tuple(kinds)


def root_file(name, limit, refusal):
    """Returns the bytes of a root-owned host file, or None when it is absent."""
    try:
        fd = os.open(ROOT / name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return None
    except OSError:
        raise Refusal(refusal) from None
    try:
        with os.fdopen(fd, 'rb') as stream:
            info = os.fstat(stream.fileno())
            if (not stat.S_ISREG(info.st_mode) or info.st_mode & 0o022
                    or (info.st_uid, info.st_gid) != (0, 0)
                    or not 0 < info.st_size <= limit):
                raise Refusal(refusal)
            return stream.read(limit + 1)
    except OSError:
        raise Refusal(refusal) from None


def store_catalogue():
    """Returns the host's Store catalogue bytes, or None when the file is absent."""
    content = root_file(
        STORE_CATALOG, STORE_CATALOG_MAX_BYTES,
        f'{STORE_CATALOG} must be a root-owned regular file of 1 byte to 16 MiB, writable by root only')
    if content is None:
        return None
    try:
        catalogue = json.loads(content)
    except (ValueError, RecursionError):
        catalogue = None
    # The portal's importer checks the offers. This only stops a wrong file
    # before the serving stack is taken down.
    if len(content) > STORE_CATALOG_MAX_BYTES or not isinstance(catalogue, dict):
        raise Refusal(f'{STORE_CATALOG} must contain a JSON object')
    return content


def store_profile(values):
    """Returns the Store settings, the catalogue to load and the status line."""
    if values.get('OTERYN_WALLET_ENABLED', 'true') != 'true':
        raise Refusal('character-services.env: OTERYN_WALLET_ENABLED must be on, sandbox sales use the wallet')
    if not any(key in values for key in (*STORE_GAME_KEYS, STORE_KINDS)):
        return {}, None, 'Store purchase off: no Game Store keys in character-services.env'
    # The portal turns the Store off, or every internal route, without a clear
    # error when one of these is missing or wrong, so refuse here instead.
    require_character_keys(values, (*STORE_GAME_KEYS, CHARACTER_TLS_BIND, *CHARACTER_TLS_FILES,
                                    'PORTAL_LCFA_INTERNAL_IDENTITY', 'OTERYN_LCFA_SOURCE_AUTHORITY'))
    if values.get('OTERYN_LCFA_ENABLED', 'true') != 'true':
        raise Refusal('character-services.env: OTERYN_LCFA_ENABLED must be on for the Store')
    if values.get('PORTAL_GAME_RESTORE_NOTICE_ENABLED') == 'true':
        require_character_keys(values, ('PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY',))
    for key in (STORE_AUTHORITY, 'OTERYN_LCFA_SOURCE_AUTHORITY'):
        require_authority(values, key)
    require_distinct_identities(values)
    kinds = store_kinds(values)
    catalogue = store_catalogue()
    status = (f'Store purchase on: {", ".join(kinds)}' if catalogue is not None
              else f'Store purchase off: {STORE_CATALOG} is absent')
    return {
        STORE_KINDS: json.dumps(kinds, separators=(',', ':')),
        # Accepted orders can still be delivered while purchase is off.
        'PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED': 'true',
        'PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED': 'true',
        'PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED': 'false' if catalogue is None else 'true',
    }, catalogue, status


def sandbox_sales(sha):
    """Settings that need neither a host file nor a Game peer."""
    def packages(rows):
        return json.dumps(rows, separators=(',', ':'))

    return {
        **dict.fromkeys(SANDBOX_SALES_FLAGS, 'true'),
        'OTERYN_SHOP_TEST_PAYMENT_KEY': random_hex_key(),
        'OTERYN_SHOP_TOP_UP_PACKAGES': packages([
            {'key': key, 'coins': coins, 'minor_units': price, 'currency': 'PLN'}
            for key, _, coins, price in SANDBOX_PACKAGES]),
        'PORTAL_COIN_PACKAGES': packages([
            {'id': identifier, 'title': f'TEST {coins} coins', 'coins': coins,
             'price': {'minor_units': price, 'currency': 'PLN', 'exponent': 2},
             'valid_for_seconds': 300}
            for _, identifier, coins, price in SANDBOX_PACKAGES]),
        # Premium snapshots name the build that produced them.
        'PLATFORM_BUILD_REVISION': sha,
    }


def random_hex_key():
    return hashlib.sha256(secrets.token_urlsafe(32).encode()).hexdigest()


def read_host_file():
    """Returns the settings of the optional host file, empty when it is absent."""
    content = root_file(
        HOST_FILE, 64 * 1024,
        f'{HOST_FILE} must be a root-owned regular file of 1 byte to 64 KiB, writable by root only')
    if content is None:
        return {}
    try:
        settings = json.loads(content, object_pairs_hook=distinct_members)
    except (ValueError, RecursionError):
        settings = None
    if not isinstance(settings, dict) or settings.keys() - {
            'keep_database', 'limits', 'edge', 'tunnel', 'portal_image', 'sample_data', 'test_host'}:
        raise Refusal(f'{HOST_FILE} must be a JSON object with only keep_database, limits, edge, '
                      'tunnel, portal_image, sample_data and test_host')
    if not isinstance(settings.get('sample_data', True), bool):
        raise Refusal(f'{HOST_FILE}: sample_data must be true or false')
    if not isinstance(settings.get('test_host', False), bool):
        raise Refusal(f'{HOST_FILE}: test_host must be true or false')
    if settings.get('portal_image', PORTAL_IMAGE) != PORTAL_IMAGE:
        raise Refusal(f'{HOST_FILE}: portal_image can only be "{PORTAL_IMAGE}"')
    if 'portal_image' in settings:
        require_test_host('portal_image')
    return settings


def host_portal_image():
    return read_host_file().get('portal_image')


def host_sample_data():
    return read_host_file().get('sample_data', True)


def host_test_host():
    return read_host_file().get('test_host', False)


def host_settings():
    """Returns (keep_database, limits, edge, tunnel) from the optional host file."""
    settings = read_host_file()
    keep = settings.get('keep_database', False)
    if not isinstance(keep, bool):
        raise Refusal(f'{HOST_FILE}: keep_database must be true or false')
    edge = settings.get('edge', False)
    if not isinstance(edge, bool):
        raise Refusal(f'{HOST_FILE}: edge must be true or false')
    if settings.get('tunnel', 'host') != 'host':
        raise Refusal(f'{HOST_FILE}: tunnel can only be "host"')
    limits = settings.get('limits', {})
    if not isinstance(limits, dict) or limits.keys() - set(LIMITED_SERVICES):
        raise Refusal(f'{HOST_FILE}: limits must map service names from {", ".join(LIMITED_SERVICES)}')
    # Docker refuses more CPUs than the host has, but only after the teardown.
    host_cpus, _ = host_capacity() if limits else (0, 0)
    for service, limit in limits.items():
        if not isinstance(limit, dict) or limit.keys() != {'cpus', 'memory'}:
            raise Refusal(f'{HOST_FILE}: limits for {service} must be an object with cpus and memory')
        cpus, memory = limit['cpus'], limit['memory']
        if isinstance(cpus, bool) or not isinstance(cpus, (int, float)) or not 0.01 <= cpus <= host_cpus:
            raise Refusal(f'{HOST_FILE}: cpus for {service} must be a number from 0.01 to the host CPU count')
        size = MEMORY_RE.fullmatch(memory) if isinstance(memory, str) else None
        if not size or int(size[1]) * (1024 if size[2] == 'g' else 1) < MINIMUM_MEMORY_MB:
            raise Refusal(f'{HOST_FILE}: memory for {service} must be like 512m or 4g, '
                          f'at least {MINIMUM_MEMORY_MB}m')
    return keep, limits, edge, 'tunnel' in settings


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def private_json(name, create=None):
    """Reads an owner-only host file. When it is absent, publishes create() once
    without replacing an existing file, or returns None when there is no create."""
    path = ROOT / name
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        if create is None:
            return None
        with tempfile.NamedTemporaryFile(mode='w', dir=ROOT) as stream:
            if os.geteuid() == 0:
                os.fchown(stream.fileno(), 0, 0)
            json.dump(create(), stream, indent=2)
            stream.write('\n')
            stream.flush()
            os.fsync(stream.fileno())
            try:
                os.link(stream.name, path)
            except FileExistsError:
                pass
        sync_directory(ROOT)
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd) as stream:
        info = os.fstat(stream.fileno())
        owner = (0, 0) if os.geteuid() == 0 else (os.geteuid(), os.getegid())
        if (not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o600
                or (info.st_uid, info.st_gid) != owner):
            raise Refusal(f'{name} must be an owner-only (0600) regular file')
        try:
            return json.load(stream)
        except (ValueError, UnicodeError):
            raise Refusal(f'{name} is invalid') from None


def database_state():
    state = private_json(DATABASE_STATE)
    if state is not None and (
            not isinstance(state, dict) or state.keys() - {'data'} != {'state', 'sha', 'catalogue'}
            or state.get('data', 'sample') not in ('sample', 'real')
            or state['state'] not in ('pending', 'complete')
            or not isinstance(state['sha'], str) or not SHA_RE.fullmatch(state['sha'])
            or not isinstance(state['catalogue'], (str, type(None)))):
        raise Refusal(f'{DATABASE_STATE} is invalid')
    return state


def write_database_state(state, sha, catalogue, data):
    with tempfile.NamedTemporaryFile(mode='w', dir=ROOT, delete=False) as stream:
        json.dump({'state': state, 'sha': sha, 'catalogue': catalogue, 'data': data}, stream)
        stream.write('\n')
        stream.flush()
        os.fsync(stream.fileno())
    os.replace(stream.name, ROOT / DATABASE_STATE)
    sync_directory(ROOT)


def database_volume_exists():
    return DATABASE_VOLUME in run(['docker', 'volume', 'ls', '--format', '{{.Name}}'],
                                  output=True).split()


def database_keys():
    """The secrets a kept database depends on: created once, before its volume."""
    def create():
        return {'password': secrets.token_urlsafe(32),
                **{name: random_hex_key() for name in ('mfa', 'reset_delivery', 'unsubscribe')}}

    keys = private_json(DATABASE_KEYS, None if database_volume_exists() else create)
    if keys is None:
        raise Refusal(f'the kept database volume exists without {DATABASE_KEYS}; restore that file '
                      'or remove the volume to start over')
    if (not isinstance(keys, dict)
            or keys.keys() != {'password', 'mfa', 'reset_delivery', 'unsubscribe'}
            or not all(isinstance(value, str) for value in keys.values())
            or not re.fullmatch(r'[A-Za-z0-9_-]{43}', keys['password'])
            or not all(re.fullmatch(r'[0-9a-f]{64}', value)
                       for name, value in keys.items() if name != 'password')):
        raise Refusal(f'{DATABASE_KEYS} has an invalid value')
    return keys


def test_accounts():
    emails = (*PLAYERS, *STAFF)

    def create():
        accounts = {}
        for email in emails:
            entry = {'password': secrets.token_urlsafe(32)}
            if email in TOTP_ACCOUNTS:
                entry['totpSecret'] = base64.b32encode(secrets.token_bytes(20)).decode('ascii')
            accounts[email] = entry
        return accounts

    accounts = private_json('test-accounts.json', create)
    if not isinstance(accounts, dict) or accounts.keys() != set(emails):
        raise Refusal('test-accounts.json has an unexpected account list')
    for email, entry in accounts.items():
        expected = {'password', 'totpSecret'} if email in TOTP_ACCOUNTS else {'password'}
        if (not isinstance(entry, dict) or entry.keys() != expected
                or not isinstance(entry['password'], str)
                or not re.fullmatch(r'[A-Za-z0-9_-]{43}', entry['password'])
                or ('totpSecret' in entry and
                    (not isinstance(entry['totpSecret'], str)
                     or not re.fullmatch(r'[A-Z2-7]{32}', entry['totpSecret'])))):
            raise Refusal('test-accounts.json has an invalid credential')
    return accounts


def configure(directory, sha):
    keep, limits, edge, tunnel = host_settings()
    # The kept rows hold hashes of these passwords. New ones would not match.
    state = database_state() if keep else None
    if state and state['state'] == 'complete' and not (ROOT / 'test-accounts.json').exists():
        raise Refusal('test-accounts.json is missing for the kept database')
    character = character_services_environment()
    control = {key: character.pop(key) for key in ADMIN_CONTROL_KEYS if key in character}
    catalog = {key: character.pop(key) for key in CATALOG_KEYS if key in character}
    lifecycle = {key: character.pop(key) for key in HOST_LIFECYCLE_KEYS if key in character}
    sample = host_sample_data()
    if not sample:
        for key, value in {**character, **control, **catalog, **lifecycle}.items():
            if SAMPLE_AUTHORITY in value:
                raise Refusal(f'character-services.env: {key} names the staging sample authority '
                              f'while {HOST_FILE} sample_data is false')
    require_public_projections(character, sample)
    if not sample:
        # These read the roster; in sample mode its authority falls back to the sample.
        for key in ('OTERYN_CHARACTER_SERVICES_ENABLED', 'OTERYN_LCFA_ENABLED'):
            if character.get(key) == 'true' and 'OTERYN_LCFA_SOURCE_AUTHORITY' not in character:
                raise Refusal(f'character-services.env: {key} needs OTERYN_LCFA_SOURCE_AUTHORITY '
                              f'while {HOST_FILE} sample_data is false')
    listener = character_compose(character)
    require_character_creation(character)
    oauth_clients = require_oauth_clients(character)
    # A test host registers them after the migration; a production host never does.
    oauth_path = directory / OAUTH_CLIENTS
    oauth_path.unlink(missing_ok=True)
    if oauth_clients and not os.path.lexists(PRODUCTION_STATE):
        write(oauth_path, json.dumps(oauth_clients) + '\n')
    if edge:
        edge_attachment(character, listener)
    if tunnel:
        host_tunnel(listener)
    agent_sans = admin_control(control, character, listener)
    peers = catalog_push(catalog, character, listener, agent_sans)
    host_lifecycle(lifecycle, character, listener, peers)
    if catalog.get(CATALOG_PUSH) == 'true':
        require_catalog_memory(limits)
    store, catalogue, store_status = store_profile(character)
    write(directory / STORE_STATUS, store_status + '\n')
    catalogue_path = directory / STORE_CATALOG
    catalogue_path.unlink(missing_ok=True)
    if catalogue is not None:
        catalogue_path.write_bytes(catalogue)
        # The portal container reads it as an unprivileged user.
        catalogue_path.chmod(0o444)
    overlay = directory / CHARACTER_COMPOSE
    if listener:
        write(overlay, json.dumps(listener) + '\n')
    else:
        overlay.unlink(missing_ok=True)
    if 'staging-gateway' in listener.get('services', {}):
        env_file(directory, CHARACTER_GATEWAY_ENV, {
            'OTERYN_ENV': 'testing',
            **{key: character[key] for key in CHARACTER_GATEWAY_KEYS if key in character},
        })
    else:
        (directory / CHARACTER_GATEWAY_ENV).unlink(missing_ok=True)
    if limits:
        write(directory / LIMITS_COMPOSE, json.dumps({'services': {
            service: {'cpus': limit['cpus'], 'mem_limit': limit['memory']}
            for service, limit in limits.items()}}) + '\n')
    db_password, smtp_password, test_password = (secrets.token_urlsafe(32) for _ in range(3))
    keys = {}
    if keep:
        keys = database_keys()
        db_password = keys['password']
        write(directory / KEEP_DATABASE, '')
    browser_password = secrets.token_urlsafe(32)
    test_db = f'postgres://staging_tests:{test_password}@127.0.0.1:5432/{TEST_DB}'
    env_file(directory, 'compose.env', {
        'STAGING_IMAGE': image_tag(sha), 'STAGING_BROWSER': image_tag(sha, 'browser'),
        'STAGING_BUILDER': image_tag(sha, 'builder'),
    })
    env_file(directory, 'postgres.env', {
        'POSTGRES_USER': 'portal', 'POSTGRES_DB': PORTAL_DB, 'POSTGRES_PASSWORD': db_password,
    })
    portal = dict.fromkeys(OFF, 'false')
    portal.update({f'OTERYN_ACCOUNT_{flag}': 'true' for flag in ACCOUNT_FLAGS})
    portal.update({flag: 'true' for flag in PUBLIC_FLAGS + ADMIN_FLAGS})
    portal['OTERYN_ADMIN_HOST'] = ORIGIN.split('://', 1)[1]
    # Opens staff write access, so it takes the host file's word and no production state.
    test_host = host_test_host() and not os.path.lexists(PRODUCTION_STATE)
    portal.update(dict.fromkeys(TEST_HOST_FLAGS + TEST_HOST_ADMIN_FLAGS, str(test_host).lower()))
    portal[DATA_BROWSER] = 'write' if test_host else 'off'
    if test_host and sample:
        portal.update(dict.fromkeys((
            'OTERYN_ADMIN_ANALYTICS_AUTHORITY', 'OTERYN_ADMIN_ANALYTICS_PRIVACY'), 'staging-sample'))
    portal.update({
        'PORTAL_WORLDS_FRESHNESS_SECONDS': '120',
        'PORTAL_WORLD_ENABLED': '1', 'PORTAL_ATLAS_DELIVERY_ENABLED': '1',
        'PORTAL_WORLD_DAILY_WORLDS': ','.join(f'019a0000-0000-7001-8000-{n:012}' for n in range(1, 4)),
        'OTERYN_ATLAS_DIRECTORY': '/app/staging-atlas',
        'PORTAL_PUBLIC_PROJECTIONS_AUTHORITY': 'staging-sample',
        'OTERYN_LCFA_SOURCE_AUTHORITY': 'staging-sample',
        'OTERYN_ACCOUNT_CHARACTERS_AUTHORITY': 'staging-sample',
        'PORTAL_STAGING_SAMPLE_DATA': 'true',
        'PORTAL_CALCULATORS_EXPERIENCE_SOURCE': 'StagingPolicy|experience',
        'PORTAL_CALCULATORS_TRAINING_SOURCE': 'StagingPolicy|training',
        'OTERYN_ENV': 'testing', 'APP_ENV': 'testing', 'OTERYN_BIND': '0.0.0.0:8080',
        'OTERYN_STATIC_DIR': '/app/static', 'OTERYN_PUBLIC_ORIGIN': ORIGIN,
        'OTERYN_WEBAUTHN_RP_ID': 'localhost', 'OTERYN_MFA_KEY': keys.get('mfa') or random_hex_key(),
        'OTERYN_RESET_DELIVERY_KEY': keys.get('reset_delivery') or random_hex_key(),
        'OTERYN_SMTP_HOST': 'mail', 'OTERYN_SMTP_PORT': '1025', 'OTERYN_SMTP_TLS_MODE': 'starttls',
        'OTERYN_SMTP_USERNAME': 'portal', 'OTERYN_SMTP_PASSWORD': smtp_password,
        'OTERYN_MAIL_FROM': 'staging@example.invalid', 'OTERYN_SMTP_FROM': 'staging@example.invalid',
        'OTERYN_NOTIFY_UNSUBSCRIBE_KEY': keys.get('unsubscribe') or random_hex_key(),
        'OTERYN_NOTIFY_UNSUBSCRIBE_URL': f'{ORIGIN}/en/unsubscribe', 'SSL_CERT_FILE': '/trust/ca.pem',
        'OTERYN_DATABASE_URL': f'postgres://portal:{db_password}@postgres:5432/{PORTAL_DB}',
    })
    portal.update(sandbox_sales(sha))
    if not sample:
        # No invented data: without its own feed and authority a page is unavailable.
        for key in (WORLD_DAILY_WORLDS, 'OTERYN_ATLAS_DIRECTORY', PROJECTIONS_AUTHORITY,
                    'OTERYN_LCFA_SOURCE_AUTHORITY', 'OTERYN_ACCOUNT_CHARACTERS_AUTHORITY',
                    'PORTAL_STAGING_SAMPLE_DATA', 'PORTAL_CALCULATORS_EXPERIENCE_SOURCE',
                    'PORTAL_CALCULATORS_TRAINING_SOURCE'):
            del portal[key]
        # Analytics refuses to start without its Game authority and policy.
        portal['OTERYN_ADMIN_ANALYTICS_PRESENT'] = 'false'
    portal.update(character)
    portal.update(store)
    if listener.get('x-game-lcfa') or (not sample and 'OTERYN_LCFA_SOURCE_AUTHORITY' in character):
        portal['OTERYN_ACCOUNT_CHARACTERS_AUTHORITY'] = character['OTERYN_LCFA_SOURCE_AUTHORITY']
    origin = public_origin()
    portal['OTERYN_ADMIN_ACCOUNT_EMAIL_WORKER_ORIGIN'] = origin
    env_file(directory, 'portal.env', portal)
    host = origin.split('://', 1)[1]
    admin = admin_origin(origin)
    # Override the loopback staff settings inherited from portal.env: staff only
    # on the admin host, or no staff panel at all.
    staff = dict.fromkeys(ADMIN_FLAGS, 'true' if admin else 'false')
    staff['OTERYN_ADMIN_HOST'] = admin.split('://', 1)[1] if admin else ''
    staff.update(dict.fromkeys(TEST_HOST_ADMIN_FLAGS, str(bool(admin) and test_host).lower()))
    staff[DATA_BROWSER] = 'write' if admin and test_host else 'off'
    if not sample:
        staff['OTERYN_ADMIN_ANALYTICS_PRESENT'] = 'false'
        write(directory / REAL_DATA, '')
    env_file(directory, 'public.env', {
        **staff,
        'OTERYN_PUBLIC_ORIGIN': origin,
        'OTERYN_WEBAUTHN_RP_ID': host.split(':', 1)[0],
        'OTERYN_NOTIFY_UNSUBSCRIBE_URL': f'{origin}/en/unsubscribe',
    })
    # No worker job reads these; its file overrides the inherited portal.env.
    env_file(directory, 'worker.env', {
        **dict.fromkeys(TEST_HOST_FLAGS + TEST_HOST_ADMIN_FLAGS, 'false'), DATA_BROWSER: 'off',
        'OTERYN_PUBLIC_ORIGIN': origin,
    })
    env_file(directory, 'browser-postgres.env', {
        'POSTGRES_USER': 'portal', 'POSTGRES_DB': 'postgres', 'POSTGRES_PASSWORD': browser_password,
    })
    env_file(directory, 'browser.env', {
        'PORTAL_E2E_ADMIN_DATABASE_URL': f'postgres://portal:{browser_password}@127.0.0.1:5432/postgres',
        'PORTAL_E2E_BINARY': STAGING_PORTAL,
        'PORTAL_E2E_SCRATCH': '/tmp/portal-e2e',
    })
    env_file(directory, 'pg-tests.env', {
        'DATABASE_URL': test_db, 'PORTAL_TEST_DATABASE_URL': test_db, 'RUST_TEST_THREADS': '1',
    })
    accounts = test_accounts()
    sensitive = [db_password, smtp_password, test_password, browser_password,
                 portal['OTERYN_MFA_KEY'], portal['OTERYN_RESET_DELIVERY_KEY'],
                 portal['OTERYN_NOTIFY_UNSUBSCRIBE_KEY'], portal['OTERYN_SHOP_TEST_PAYMENT_KEY']]
    sensitive.extend(value for entry in accounts.values() for value in entry.values())
    # Switches and numbers from the host file are no secrets; redacting "true" or
    # "30" would blank every report.
    sensitive.extend(value for values in (character, control, catalog, lifecycle)
                     for value in values.values() if len(value) >= SENSITIVE_LENGTH)
    sensitive.extend(commerce_provider(directory, test_host, bool(admin)))
    return smtp_password, test_password, accounts, sensitive


def compose(directory, *args, qualification=False, **kwargs):
    project = f'{PROJECT}-qualification' if qualification else PROJECT
    files = ['-f', str(ROOT / 'staging.compose.yml')]
    overlay = directory / CHARACTER_COMPOSE
    if not qualification and overlay.is_file():
        files.extend(['-f', str(overlay)])
    commerce = directory / COMMERCE_COMPOSE
    if not qualification and commerce.is_file():
        files.extend(['-f', str(commerce)])
    limits = directory / LIMITS_COMPOSE
    if not qualification and limits.is_file():
        files.extend(['-f', str(limits)])
    return run(['docker', 'compose', '-p', project, '--project-directory', str(directory),
                '--env-file', str(directory / 'compose.env'), *files, *args], **kwargs)


def install_tls(directory, smtp_password=None):
    with tempfile.TemporaryDirectory(dir=directory) as temporary:
        tls = Path(temporary)
        run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-noenc', '-days', '7',
             '-subj', '/CN=Oracle Staging CA', '-addext', 'basicConstraints=critical,CA:TRUE',
             '-keyout', 'ca-key.pem', '-out', 'ca.pem'], cwd=tls)
        files = [('trust/ca.pem', (tls / 'ca.pem').read_bytes(), 0o444)]
        run(['openssl', 'req', '-newkey', 'rsa:2048', '-noenc', '-subj', '/CN=mail',
             '-keyout', 'key.pem', '-out', 'leaf.csr'], cwd=tls)
        (tls / 'extensions').write_text('subjectAltName=DNS:mail\nextendedKeyUsage=serverAuth\n')
        run(['openssl', 'x509', '-req', '-in', 'leaf.csr', '-CA', 'ca.pem', '-CAkey',
             'ca-key.pem', '-CAcreateserial', '-days', '7', '-extfile', 'extensions',
             '-out', 'leaf.pem'], cwd=tls)
        for name in ('key.pem', 'leaf.pem'):
            files.append((f'mail/{name}', (tls / name).read_bytes(), 0o444))
        if smtp_password is not None:
            files.append(('mail/auth', f'portal:{smtp_password}\n'.encode(), 0o444))
        payload = io.BytesIO()
        with tarfile.open(fileobj=payload, mode='w') as archive:
            for name, data, mode in files:
                item = tarfile.TarInfo(name)
                item.size, item.mode = len(data), mode
                archive.addfile(item, io.BytesIO(data))
        compose(directory, 'run', '--rm', '--no-deps', '-T', 'tls-install', data=payload.getvalue())


def refresh_password_ranges(directory):
    try:
        fresh = compose(directory, *STAGING_PSQL, '-Atc', PASSWORD_RANGES_FRESH,
                        output=True).strip()
        if fresh == 'f':
            compose(directory, *STAGING_PSQL, data=PASSWORD_RANGE_FIXTURE, timeout=600)
        elif fresh != 't':
            raise Refusal('unexpected staging password range freshness result')
    except subprocess.SubprocessError as error:
        raise Refusal(f'Staging password range refresh failed ({type(error).__name__})') from None


def refresh_fixtures():
    with deploy_lock():
        sha = pointer('current')
        if sha is None:
            return 0
        production_idle()
        directory = ROOT / 'run' / sha
        refresh_password_ranges(directory)

        receipt = directory / MAIL_TLS_RECEIPT
        try:
            age = time.time() - receipt.stat().st_mtime
        except FileNotFoundError:
            pass  # A retained deployment can predate the receipt.
        else:
            if 0 <= age < MAIL_TLS_RENEWAL_SECONDS:
                return 0
        try:
            install_tls(directory)
            # Mailpit loads its leaf at startup. The portal processes load the new trust root.
            compose(directory, 'restart', 'mail', 'portal', 'portal-public', 'worker')
            wait_ready(directory)
        except subprocess.SubprocessError as error:
            raise Refusal(f'Staging mail TLS refresh failed ({type(error).__name__})') from None
        write(receipt, '')
        return 0


def character_profile(directory):
    overlay = directory / CHARACTER_COMPOSE
    try:
        return json.loads(overlay.read_text())
    except FileNotFoundError:
        return {}


def container_id(directory, service, **kwargs):
    container = compose(directory, 'ps', '--all', '--quiet', '--no-trunc', service,
                        output=True, timeout=2, **kwargs).strip()
    return container if re.fullmatch(r'[a-f0-9]{64}', container) else None


def tunnel_enabled(directory):
    try:
        setting = (directory / 'tunnel-profile').read_text().strip()
    except FileNotFoundError:
        # A pre-upgrade stack never recorded its profile on disk. Read only the
        # running portal's proxy-mode bit, even if its token has since been removed.
        portal = container_id(directory, 'portal-public')
        if not portal:
            raise Refusal('cannot determine the retained staging tunnel profile')
        setting = run(['docker', 'inspect', '--type', 'container', '--format',
                       '{{range .Config.Env}}{{if eq . "OTERYN_TRUSTED_PROXY_MODE=cloudflare-tunnel"}}'
                       'enabled{{end}}{{end}}', portal], output=True, timeout=2).strip() or 'disabled'
    if setting not in ('enabled', 'disabled'):
        raise Refusal('invalid staging tunnel profile')
    return setting == 'enabled'


def tunnel_ready(directory):
    if not tunnel_enabled(directory):
        return True
    connector = container_id(directory, 'cloudflared', env={'COMPOSE_PROFILES': 'edge-tunnel'})
    if not connector:
        return False
    # The startup healthcheck can remain green across several failed probes.
    # Run the same readiness command against the connector's live metrics.
    run(['docker', 'exec', connector, 'cloudflared', 'tunnel',
         '--metrics', '127.0.0.1:20241', 'ready'], timeout=3)
    return True


def ready(directory, tunnel=True):
    connection = http.client.HTTPConnection('127.0.0.1', 18080, timeout=2)
    try:
        for path in ('/readyz', *STATIC_PATHS):
            connection.request('GET', path)
            response = connection.getresponse()
            if response.status != 200:
                return False
            # The origin opened the file before returning 200. Bound the
            # host's probe to response headers and close before the next GET.
            connection.close()
    except (OSError, http.client.HTTPException):
        return False
    finally:
        connection.close()

    try:
        worker = container_id(directory, 'worker')
        if not worker:
            return False
        inspect = ['docker', 'inspect', '--type', 'container', '--format',
                   '{{if and .State.Running (not .State.Restarting)}}{{.State.StartedAt}}{{end}}',
                   worker]
        # A heartbeat written by a previous worker incarnation cannot qualify this one.
        started = run(inspect, output=True, timeout=2).strip()
        if not started:
            return False
        run(['docker', 'exec', worker, '/app/oteryn-portal', 'check-readiness',
             'worker', started], timeout=3)
        if 'staging-gateway' in character_profile(directory).get('services', {}):
            compose(directory, 'exec', '-T', 'staging-gateway', '/app/oteryn-portal',
                    'check-readiness', 'gateway', timeout=3,
                    env={'COMPOSE_PROFILES': 'character-services'})
        # A configured connector that lost its edge fails live readiness.
        return (not tunnel or tunnel_ready(directory)) and run(inspect, output=True, timeout=2).strip() == started
    except (OSError, ValueError, subprocess.SubprocessError):
        return False


def wait_ready(directory, timeout=90):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        # The tunnel is published only after the origin is ready.
        if ready(directory, tunnel=False):
            return
        time.sleep(1)
    if 'staging-gateway' in character_profile(directory).get('services', {}):
        raise Refusal('portal, worker or gateway readiness deadline expired')
    raise Refusal('portal or worker readiness deadline expired')


def seed_accounts(directory, accounts):
    for email, entry in accounts.items():
        args = {'email': email, 'password': entry['password'],
                'verified': email != 'player-new@staging.invalid'}
        if email in STAFF:
            args['role'] = STAFF[email]
        try:
            seeded = seed(directory, 'account', args, output='totpSecret' in entry)
            if 'totpSecret' in entry:
                seed(directory, 'account-mfa', {'accountId': json.loads(seeded)['accountId'], **entry})
        except (subprocess.SubprocessError, ValueError, KeyError, TypeError):
            raise Refusal(f'account seed failed for {email}') from None


def seed_store_catalogue(directory):
    catalogue = directory / STORE_CATALOG
    if not catalogue.is_file():
        return
    try:
        compose(directory, 'run', '--rm', '--no-deps', '-T', '--volume',
                f'{catalogue}:{STORE_CATALOG_MOUNT}:ro', 'portal', 'seed', 'store-catalog', '-',
                data=json.dumps({'file': STORE_CATALOG_MOUNT}).encode())
    except subprocess.SubprocessError:
        raise Refusal(f'the portal did not accept {STORE_CATALOG}') from None


def seed_oauth_clients(directory):
    """An idempotent ensure of the row that a desktop game login needs."""
    path = directory / OAUTH_CLIENTS
    if not path.is_file():
        return
    for client in json.loads(path.read_text()):
        try:
            seed(directory, 'oauth-native-client', {'clientId': client})
        except subprocess.SubprocessError:
            raise Refusal('the OAuth native client of PORTAL_OAUTH_CONFIG could not be registered') from None


def seed(directory, entity, args, *, output=False):
    return compose(directory, 'run', '--rm', '--no-deps', '-T', 'portal',
                   'seed', entity, '-', data=json.dumps(args).encode(), output=output)


def sample_ids(group, numbers):
    """The fixed ids of staging-sample-data.sql, as a PL/pgSQL array."""
    ids = ','.join(f"'019a0000-0000-{group}-8000-{number:012}'" for number in numbers)
    return f'ARRAY[{ids}]::uuid[]'


# What staging-sample-data.sql inserts or changes, in an order that keeps foreign
# keys valid: (table, statement). world_status and the epoch fences come last, in
# SAMPLE_FINAL. The stats tables also hold what the worker derived from it.
SAMPLE_REMOVAL = (
    ('public_snapshots', """DELETE FROM public_snapshots WHERE payload->>'source_authority' = 'staging-sample'
        OR (family = 'character_profile' AND subject = ANY(v_characters::text[]))
        OR (family = 'highscores' AND split_part(subject, ':', 1) = ANY(v_worlds::text[]))"""),
    ('public_deaths_v2', "DELETE FROM public_deaths_v2 WHERE authority = 'staging-sample'"),
    ('public_deaths_v2_occurrences',
     'DELETE FROM public_deaths_v2_occurrences WHERE subject = ANY(v_characters::text[])'),
    ('public_deaths_v2_watermark', "DELETE FROM public_deaths_v2_watermark WHERE authority = 'staging-sample'"),
    ('public_houses_v2', "DELETE FROM public_houses_v2 WHERE source_authority = 'staging-sample'"),
    ('public_houses_v2_watermark',
     "DELETE FROM public_houses_v2_watermark WHERE source_authority = 'staging-sample'"),
    ('today_snapshots', "DELETE FROM today_snapshots WHERE authority = 'staging-sample'"),
    ('today_watermarks', "DELETE FROM today_watermarks WHERE authority = 'staging-sample'"),
    ('stats_world_kills_v2', "DELETE FROM stats_world_kills_v2 WHERE source_authority = 'staging-sample'"),
    ('league_subjects', "DELETE FROM league_subjects WHERE authority = 'staging-sample'"),
    ('pd_party_posts', 'DELETE FROM pd_party_posts WHERE id = ANY(v_posts)'),
    ('stats_character_daily', 'DELETE FROM stats_character_daily WHERE character_ref = ANY(v_characters)'),
    ('stats_character_events', 'DELETE FROM stats_character_events WHERE character_ref = ANY(v_characters)'),
    ('stats_world_samples', 'DELETE FROM stats_world_samples WHERE world = ANY(v_worlds)'),
    ('stats_world_daily', 'DELETE FROM stats_world_daily WHERE world = ANY(v_worlds)'),
    ('stats_projection_cursors', """DELETE FROM stats_projection_cursors
        WHERE split_part(subject, ':', 1) = ANY((v_worlds || v_characters || v_guilds)::text[])"""),
    ('character_profiles', 'DELETE FROM character_profiles WHERE character_id = ANY(v_characters)'),
    ('account_characters', 'DELETE FROM account_characters WHERE character_id = ANY(v_characters)'),
    ('account_character_snapshots',
     "DELETE FROM account_character_snapshots WHERE source_authority = 'staging-sample'"),
    ('account_character_feed', """UPDATE account_character_feed SET highest_epoch = NULL, watermark_epoch = NULL,
            source_authority = NULL, complete_through = NULL, observed_at = NULL, updated_at = now()
        WHERE id = 1 AND (source_authority = 'staging-sample' OR (source_authority IS NULL
            AND highest_epoch = '1' AND NOT EXISTS (SELECT 1 FROM account_character_snapshots)))"""),
    ('sanctions', 'DELETE FROM sanctions WHERE id = v_sanction'),
    ('collection_cards', 'DELETE FROM collection_cards WHERE id = ANY(v_cards)'),
    # Absence hides an entry. A key that real content also has keeps its row.
    ('world_visibility', """DELETE FROM world_visibility v WHERE EXISTS (SELECT 1 FROM world_entities e
            WHERE e.version_id = v_catalogue AND e.kind = v.kind AND e.key = v.key)
        AND NOT EXISTS (SELECT 1 FROM world_entities e
            WHERE e.version_id <> v_catalogue AND e.kind = v.kind AND e.key = v.key)"""),
    ('world_admin_names', """DELETE FROM world_admin_names v WHERE EXISTS (SELECT 1 FROM world_entities e
            WHERE e.version_id = v_catalogue AND e.kind = v.kind AND e.key = v.key)
        AND NOT EXISTS (SELECT 1 FROM world_entities e
            WHERE e.version_id <> v_catalogue AND e.kind = v.kind AND e.key = v.key)"""),
    ('world_active_version', """UPDATE world_active_version SET version_id = NULLIF(version_id, v_catalogue),
            previous_version_id = NULLIF(previous_version_id, v_catalogue), updated_at = now()
        WHERE v_catalogue IN (version_id, previous_version_id)"""),
)
# Run only when nothing else refers to a sample world.
SAMPLE_FINAL = (
    ('world_status', 'DELETE FROM world_status WHERE id = ANY(v_worlds)'),
    # No authority is stored with this fence: reset it only when no publication remains.
    ('public_projection_state', """UPDATE public_projection_state SET highest_epoch = NULL
        WHERE id = 1 AND highest_epoch = 1
          AND NOT EXISTS (SELECT 1 FROM public_snapshots)
          AND NOT EXISTS (SELECT 1 FROM public_deaths_v2)
          AND NOT EXISTS (SELECT 1 FROM public_deaths_v2_watermark)
          AND NOT EXISTS (SELECT 1 FROM public_houses_v2)
          AND NOT EXISTS (SELECT 1 FROM public_houses_v2_watermark)
          AND NOT EXISTS (SELECT 1 FROM today_snapshots)
          AND NOT EXISTS (SELECT 1 FROM today_watermarks)
          AND NOT EXISTS (SELECT 1 FROM stats_world_kills_v2)
          AND NOT EXISTS (SELECT 1 FROM stats_v2_watermarks)
          AND NOT EXISTS (SELECT 1 FROM stats_v2_subjects)
          AND NOT EXISTS (SELECT 1 FROM public_character_families_v2)"""),
)
# Removed with its entries unless something people made still needs it, then hidden.
SAMPLE_VERSIONED = ('world_entities', 'world_versions')
# Tables the sample SQL writes that the removal leaves as they are.
SAMPLE_KEPT = {
    'accounts': 'the test accounts and their settings stay',
    'premium_authority': 'the immutable premium history refers to it',
    'premium_ledger': 'immutable history',
    'premium_audit': 'immutable history',
}
# Rows that would be changed or left dangling without a foreign key refusing it.
SAMPLE_BLOCKERS = (
    ('player_reports.sanction_id', 'SELECT count(*) FROM player_reports WHERE sanction_id = v_sanction'),
    ('support_character_enforcement_decisions.sanction_id',
     'SELECT count(*) FROM support_character_enforcement_decisions WHERE sanction_id = v_sanction'),
    ('collection_decks.cards', 'SELECT count(*) FROM collection_decks WHERE cards && v_cards'),
    ('support_appeal_workflows.sanction_id',
     'SELECT count(*) FROM support_appeal_workflows WHERE sanction_id = v_sanction'),
    ('stats_watches.target_id',
     'SELECT count(*) FROM stats_watches WHERE target_id = ANY(v_characters || v_guilds)'),
    ('pd_scoped_reminders.character_id',
     'SELECT count(*) FROM pd_scoped_reminders WHERE character_id = ANY(v_characters)'),
    ('collection_decks.character_id',
     'SELECT count(*) FROM collection_decks WHERE character_id = ANY(v_characters)'),
    ('collection_battles.character_id',
     'SELECT count(*) FROM collection_battles WHERE character_id = ANY(v_characters)'),
)


def sample_removal_sql(apply):
    """One transaction that reports, per table, what it removes. A dry run rolls it back."""
    def step(table, statement):
        return (f"{statement};\nGET DIAGNOSTICS v_total = ROW_COUNT;\n"
                f"v_done := v_done || jsonb_build_object('{table}', v_total);\n")

    checks = ''.join(
        f"v_total := ({query});\nIF v_total > 0 THEN v_blockers := array_append(v_blockers, '{name}'); END IF;\n"
        for name, query in SAMPLE_BLOCKERS)
    steps = ''.join(step(*entry) for entry in SAMPLE_REMOVAL if entry[0] != 'collection_cards')
    cards = next(entry for entry in SAMPLE_REMOVAL if entry[0] == 'collection_cards')
    final = ''.join(step(*entry) for entry in SAMPLE_FINAL)
    return f"""BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '120s';
CREATE TEMP TABLE removal_report (action text, item text, total bigint) ON COMMIT DROP;
DO $removal$
DECLARE
v_worlds uuid[] := {sample_ids('7001', range(1, 4))};
v_characters uuid[] := {sample_ids('7002', range(1, 51))};
v_guilds uuid[] := {sample_ids('7003', range(1, 4))};
v_posts uuid[] := {sample_ids('7005', (1, 3, 7, 17))};
v_cards uuid[] := {sample_ids('7010', (1, 2))};
v_sanction uuid := '019a0000-0000-7006-8000-000000000001';
v_premium uuid := '019a0000-0000-7006-8000-000000000002';
v_catalogue uuid := '019a0000-0000-7007-8000-000000000001';
v_done jsonb := '{{}}';
v_blockers text[] := '{{}}';
v_hidden bigint := 0;
v_total bigint;
v_entries bigint;
v_referrer text;
v_target record;
BEGIN
BEGIN
{checks}{steps}{step(*cards)}BEGIN
DELETE FROM world_entities WHERE version_id = v_catalogue;
GET DIAGNOSTICS v_entries = ROW_COUNT;
DELETE FROM world_versions WHERE id = v_catalogue;
GET DIAGNOSTICS v_total = ROW_COUNT;
v_done := v_done || jsonb_build_object('world_entities', v_entries, 'world_versions', v_total);
EXCEPTION WHEN foreign_key_violation THEN
v_hidden := 1;
END;
-- Every other column that can name a world, with or without a foreign key.
FOR v_target IN
    SELECT n.nspname, c.relname, a.attname
    FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace
    JOIN pg_type t ON t.oid = a.atttypid
    WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition AND a.attnum > 0 AND NOT a.attisdropped
      AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'
      AND a.attname LIKE '%world%' AND t.typname IN ('uuid', '_uuid', 'text', '_text')
      AND c.relname <> 'world_status'
LOOP
    EXECUTE format('SELECT count(*) FROM %I.%I WHERE %I::text LIKE ANY ($1)',
                   v_target.nspname, v_target.relname, v_target.attname)
        INTO v_total USING ARRAY(SELECT '%' || id::text || '%' FROM unnest(v_worlds) AS id);
    IF v_total > 0 THEN
        v_blockers := array_append(v_blockers, v_target.relname || '.' || v_target.attname);
    END IF;
END LOOP;
IF cardinality(v_blockers) > 0 THEN
    RAISE EXCEPTION USING ERRCODE = 'SB001', MESSAGE = 'sample data is still referenced';
END IF;
{final}DROP FUNCTION IF EXISTS staging_refresh_sample_feed();
EXCEPTION
WHEN SQLSTATE 'SB001' THEN NULL;
WHEN foreign_key_violation THEN
    GET STACKED DIAGNOSTICS v_referrer = TABLE_NAME;
    v_blockers := array_append(v_blockers, v_referrer);
END;
INSERT INTO removal_report SELECT 'remove', key, value::bigint FROM jsonb_each_text(v_done);
INSERT INTO removal_report SELECT 'blocked', unnest(v_blockers), 0;
INSERT INTO removal_report SELECT 'hidden', 'world_versions', v_hidden WHERE v_hidden > 0;
INSERT INTO removal_report SELECT 'kept', 'premium_ledger', count(*) FROM premium_ledger
    WHERE request_id = v_premium;
INSERT INTO removal_report SELECT 'kept', 'premium_audit', count(*) FROM premium_audit
    WHERE request_id = v_premium;
END $removal$;
SELECT action || ' ' || item || ' ' || total FROM removal_report ORDER BY action, item;
{'COMMIT' if apply else 'ROLLBACK'};
""".encode()


def run_sample_removal(directory, apply):
    try:
        report = compose(directory, *STAGING_PSQL, '-q', '-At', data=sample_removal_sql(apply),
                         output=True, timeout=600).splitlines()
    except subprocess.SubprocessError:
        raise Refusal('the sample data removal failed, possibly on a lock; its transaction changed nothing') from None
    for line in report:
        print(line)
    blocked = [line.split()[1] for line in report if line.startswith('blocked ')]
    if blocked:
        raise Refusal(f'sample data is still referenced by {", ".join(blocked)}; nothing was removed')


def remove_sample_data(apply):
    """Takes a kept database from sample to real data. A dry run unless apply."""
    require_test_host('remove-sample-data', 'staging-deploy.py')
    with deploy_lock():
        production_idle()
        if not host_settings()[0]:
            raise Refusal(f'{HOST_FILE}: remove-sample-data needs keep_database; a database that is '
                          'not kept starts empty at every deploy')
        if apply and host_sample_data():
            raise Refusal(f'set "sample_data": false in {HOST_FILE} before --apply; '
                          'otherwise the next deploy still expects the sample data')
        state = database_state()
        sha = pointer('current')
        if sha is None or state is None or state['state'] != 'complete' or not database_volume_exists():
            raise Refusal('remove-sample-data needs a serving stack with a completely installed kept database')
        if (ROOT / MIGRATION_UNFINISHED).exists():
            raise Refusal('a migration of the kept database is unfinished; deploy successfully first')
        directory = ROOT / 'run' / sha
        run_sample_removal(directory, False)
        if not apply:
            print('Dry run: nothing changed. Run again with --apply to remove these rows.')
            return 0
        # Checks the free space for the dump.
        installed_database(True, False)
        # A stack deployed for real data has no sample feed to stop.
        stopped = ('worker',) if (directory / REAL_DATA).exists() else ('sample-feed', 'worker')
        restart = stopped
        try:
            try:
                # Both write rows that come from the sample data.
                compose(directory, 'stop', *stopped)
                dump_database(directory, state['sha'])
                run_sample_removal(directory, True)
                restart = ('worker',)
                write_database_state('complete', state['sha'], state['catalogue'], 'real')
            finally:
                compose(directory, 'start', *restart)
        except subprocess.SubprocessError:
            raise Refusal('the staging services could not be stopped or started; deploy again') from None
        print(f'Sample data removed. The dump taken before it is in {DUMPS}/.')
        return 0


def replace_stack(directory, sha, smtp_password, accounts, sample_sql, *, prepared):
    tunnel = tunnel_environment()
    if os.path.lexists(ROOT / HOST_FILE):
        # The serving portal-public can hold a fixed address, and Compose would first
        # apply changed network settings to the serving stack. The check reads only
        # files of the image, so run it outside Compose.
        compose(prepared, 'config', '--quiet', env={'COMPOSE_PROFILES': 'character-services'})
        check_image(image_tag(sha))
    else:
        for service in ('portal', 'portal-public'):
            compose(prepared, 'run', '--rm', '--no-deps', '-T', service, 'check-image',
                    env=tunnel or None, timeout=120)
    if tunnel:
        compose(prepared, 'pull', 'cloudflared', env=tunnel)
    # Recheck eligibility after preparation, immediately before teardown. A
    # refusal leaves the serving stack and its configuration untouched.
    production_idle()
    qualify(sha)
    verify_build(directory, sha)
    # Status observes the live stack under a shared lock, so it never reports
    # a SHA as current while its stack is being torn down or started.
    with host_lock('stack.lock'):
        replace_live_stack(directory, sha, smtp_password, accounts, sample_sql, tunnel, prepared)


def installed_database(keep, sample):
    """Returns the state of a finished kept database, or None for a fresh one.
    Runs before the teardown and refuses whatever could lose or orphan rows."""
    state = database_state()
    if not keep:
        if state is not None:
            raise Refusal(f'{HOST_FILE} no longer keeps the database that {DATABASE_STATE} records; '
                          'remove that file to let the deploy discard it')
        return None
    if not database_volume_exists():
        return None
    if state is None:
        raise Refusal(f'the kept database volume exists without {DATABASE_STATE}; restore that file '
                      'or remove the volume to start over')
    if state['state'] == 'pending':
        # That installation never served, so nobody wrote to it.
        return None
    if sample and state.get('data') == 'real':
        raise Refusal(f'{HOST_FILE}: sample_data is true, but the kept database holds real data '
                      f'(installed or cleaned without samples); keep "sample_data": false')
    source = Path(run(['docker', 'volume', 'inspect', '--format', '{{.Mountpoint}}', DATABASE_VOLUME],
                      output=True).strip())
    if not source.is_absolute() or not source.is_dir():
        raise Refusal('the kept database volume could not be measured')
    used = 0
    for parent, _, files in os.walk(source):
        for name in files:
            try:
                used += os.lstat(os.path.join(parent, name)).st_blocks * 512
            except FileNotFoundError:
                pass  # The serving database recycles its own files.
    if shutil.disk_usage(ROOT).free < used + DUMP_MARGIN:
        raise Refusal('not enough free disk space to dump the kept database')
    return state


def dump_database(directory, sha):
    """Publishes a checked dump of the database that build sha last migrated."""
    dumps = ROOT / DUMPS
    dumps.mkdir(mode=0o700, exist_ok=True)
    info = dumps.lstat()
    if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid()
            or stat.S_IMODE(info.st_mode) != 0o700):
        raise Refusal(f'{DUMPS} must be an owner-only (0700) directory')
    for stale in dumps.glob('.partial-*'):
        stale.unlink()
    fd, temporary = tempfile.mkstemp(prefix='.partial-', dir=dumps)
    try:
        with os.fdopen(fd, 'w+b') as stream:
            compose(directory, 'exec', '-T', 'postgres', 'pg_dump', '-Fc', '-U', 'portal',
                    '-d', PORTAL_DB, stdout=stream, timeout=3600)
            os.fsync(stream.fileno())
            stream.seek(0)
            compose(directory, 'exec', '-T', 'postgres', 'pg_restore', '--list',
                    stdin=stream, timeout=600)
        stamp = time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())
        partial = '-partial' if (ROOT / MIGRATION_UNFINISHED).exists() else ''
        os.replace(temporary, dumps / f'{stamp}-{sha[:8]}{partial}.dump')
        sync_directory(dumps)
    except (OSError, subprocess.SubprocessError):
        Path(temporary).unlink(missing_ok=True)
        raise Refusal('the kept database could not be dumped; no migration was run') from None
    saved = sorted(dumps.glob('*.dump'))
    keep = saved[-DUMPS_KEPT:]
    clean = [path for path in saved if not path.name.endswith('-partial.dump')]
    # Failed migrations must not push out the dump that going back needs.
    if clean and clean[-1] not in keep:
        keep = [clean[-1], *keep[1:]]
    for old in saved:
        if old not in keep:
            old.unlink()


def migrate_kept_database(directory):
    """Migrates a database whose size, and so the time this takes, keeps growing."""
    name = f'{PROJECT}_migrate'
    remove = ['docker', 'container', 'rm', '--force', name]
    # An interrupted deploy can leave one behind.
    run(remove, check=False)
    try:
        compose(directory, 'run', '--rm', '--no-deps', '-T', '--name', name, 'portal', 'migrate',
                timeout=MIGRATE_TIMEOUT)
    except subprocess.TimeoutExpired:
        # Only the Docker client ended; the container would keep migrating.
        run(remove, check=False)
        raise Refusal('the kept database was not migrated in time; its dump is in dumps/') from None


def replace_live_stack(directory, sha, smtp_password, accounts, sample_sql, tunnel, prepared):
    keep = (prepared / KEEP_DATABASE).exists()
    sample = not (prepared / REAL_DATA).exists()
    installed = installed_database(keep, sample)
    # A property of the database: only a fresh install or the removal changes it.
    data = installed.get('data', 'sample') if installed else ('sample' if sample else 'real')
    current = ROOT / 'run' / 'current'
    current.unlink(missing_ok=True)
    # Tear down optional services even when their host configuration was removed.
    compose(prepared, 'down', '--remove-orphans', '--timeout', '15',
            env={'COMPOSE_PROFILES': 'edge-tunnel,character-services'})
    # Optional files that the new configuration omits must not survive a replay.
    for name in (CHARACTER_COMPOSE, CHARACTER_GATEWAY_ENV, STORE_CATALOG, LIMITS_COMPOSE, KEEP_DATABASE,
                 COMMERCE_COMPOSE, COMMERCE_KEY, REAL_DATA, OAUTH_CLIENTS):
        if not (prepared / name).exists():
            (directory / name).unlink(missing_ok=True)
    for path in prepared.iterdir():
        path.replace(directory / path.name)
    write(directory / 'tunnel-profile', 'enabled\n' if tunnel else 'disabled\n')
    if keep and not installed:
        # Until this says complete, a later deploy starts over with a new volume.
        write_database_state('pending', sha, None, data)
    for suffix in ('data', 'trust', 'mail_tls', 'browser_tls'):
        if suffix == 'data' and installed:
            continue
        volume = f'{PROJECT}_{suffix}'
        if run(['docker', 'volume', 'inspect', volume], check=False).returncode == 0:
            run(['docker', 'volume', 'rm', volume])
    receipt = directory / MAIL_TLS_RECEIPT
    receipt.unlink(missing_ok=True)
    install_tls(directory, smtp_password)
    compose(directory, 'up', '-d', '--wait', '--wait-timeout', '90', 'postgres', 'mail')
    unfinished = ROOT / MIGRATION_UNFINISHED
    if installed:
        dump_database(directory, installed['sha'])
        write(unfinished, f'{sha}\n')
        sync_directory(ROOT)
        migrate_kept_database(directory)
        write_database_state('complete', sha, installed['catalogue'], data)
    # A fresh volume has nothing left over from an earlier migration.
    unfinished.unlink(missing_ok=True)
    oneoff = ('run', '--rm', '--no-deps', '-T', 'portal')
    if not installed:
        compose(directory, *oneoff, 'migrate')
    # Installs only documents that nobody has edited or published yet.
    compose(directory, *oneoff, 'install-legal-pages')
    if not installed:
        seed_accounts(directory, accounts)
    catalogue = directory / STORE_CATALOG
    digest = hashlib.sha256(catalogue.read_bytes()).hexdigest() if catalogue.is_file() else None
    # Importing the same file again would undo a later activation by staff.
    if not installed or digest != installed['catalogue']:
        seed_store_catalogue(directory)
    seed_oauth_clients(directory)
    if installed:
        refresh_password_ranges(directory)
    else:
        compose(directory, *STAGING_PSQL, data=REGISTRATION_POLICY, timeout=600)
        if sample:
            try:
                compose(directory, *STAGING_PSQL, data=sample_sql)
            except subprocess.SubprocessError:
                raise Refusal('staging sample data could not be applied') from None
    profile = character_profile(directory)
    if profile.get('x-game-lcfa'):
        compose(directory, *STAGING_PSQL, data=GAME_LCFA_HANDOFF)
    if keep:
        write_database_state('complete', sha, digest or (installed or {}).get('catalogue'), data)
    services = ['portal', 'portal-public', 'worker', 'ingress', *(['sample-feed'] if sample else [])]
    profiles = tunnel.copy()
    listeners = [name for name in ('character-services', 'staging-gateway')
                 if name in profile.get('services', {})]
    if listeners:
        services.extend(listeners)
        profiles['COMPOSE_PROFILES'] = ','.join(
            profile for profile in (profiles.get('COMPOSE_PROFILES'), 'character-services') if profile)
    if tunnel:
        compose(directory, 'up', '-d', '--wait', '--wait-timeout', '90', *services, env=profiles)
    elif profiles:
        compose(directory, 'up', '-d', *services, env=profiles)
    else:
        compose(directory, 'up', '-d', *services)
    wait_ready(directory)
    # Publish the tunnel only after the origin serves its static assets.
    if tunnel:
        compose(directory, 'up', '-d', '--wait', '--wait-timeout', '90', 'cloudflared', env=profiles)
    write(receipt, '')
    write(current, sha + '\n')


# Use the CI launcher on a disposable PostgreSQL cluster in the browser's
# network namespace. Neither service joins the deployed portal's network.
BROWSER = r"""
const fs = require('node:fs');
const https = require('node:https');
const path = require('node:path');
const { Client } = require('pg');
const { spawn } = require('node:child_process');
const { setTimeout: delay } = require('node:timers/promises');

const scratch = process.env.PORTAL_E2E_SCRATCH;
const envFile = scratch + '/env.json';
const authDirectory = scratch + '/auth';
const reportFile = process.env.PLAYWRIGHT_JSON_OUTPUT_FILE;
const configFile = '/tmp/staging.config.mjs';

function portalGet(path, headers = {}) {
  return new Promise(resolve => {
    const request = https.get({
      hostname: 'localhost', family: 4, port: 18443, path, headers,
      ca: fs.readFileSync(scratch + '/ca.pem'), timeout: 2000,
    }, response => {
      response.resume();
      resolve(response.statusCode);
    });
    request.on('timeout', () => request.destroy());
    request.on('error', () => resolve(0));
  });
}

async function keepStaffFixtureActive() {
  try {
    const {cookies} = JSON.parse(fs.readFileSync(authDirectory + '/staff-pl-1440.json', 'utf8'));
    const session = cookies.find(cookie => cookie.name === '__Host-oteryn_session' &&
      cookie.domain === 'localhost' && /^[a-f0-9]{64}$/.test(cookie.value));
    if (session) await portalGet('/admin', {cookie: session.name + '=' + session.value});
  } catch {
    // The staff bootstrap test writes the private fixture after signing in.
    return;
  }
}

async function seedPasswordRanges() {
  const { PORTAL_E2E_DATABASE_URL } = JSON.parse(fs.readFileSync(envFile, 'utf8'));
  const client = new Client({
    connectionString: PORTAL_E2E_DATABASE_URL,
    connectionTimeoutMillis: 2000,
    statement_timeout: 600_000,
  });
  try {
    await client.connect();
    await client.query(process.argv[2]);
  } finally {
    await client.end();
  }
}

function startupFailure(message) {
  process.stdout.write(JSON.stringify({
    stats: {expected: 0, unexpected: 0, flaky: 0, skipped: 0},
    suites: [], errors: [{message}],
  }));
  return 1;
}

function publish(report, ledgerDirectory) {
  // Assertion messages, attachments and stdout may contain generated credentials.
  // Send only test metadata and a fixed classification for each failure.
  function suites(input) {
    return input.map(suite => ({
      suites: suites(suite.suites ?? []),
      specs: (suite.specs ?? []).map(spec => ({
        file: spec.file, title: spec.title,
        tests: spec.tests.map(test => ({
          status: test.status, projectName: test.projectName,
          results: test.results.slice(-1).map(result => ({
            error: {message: {
              timedOut: 'test timed out', failed: 'test failed', interrupted: 'test interrupted',
            }[result.status] ?? 'test did not pass'},
          })),
        })),
      })),
    }));
  }
  const ledgerFiles = fs.readdirSync(ledgerDirectory, {withFileTypes: true})
    .filter(entry => entry.isFile() && entry.name.endsWith('.jsonl') &&
      fs.statSync(path.join(ledgerDirectory, entry.name)).size > 0).length;
  process.stdout.write(JSON.stringify({
    stats: report.stats, suites: suites(report.suites), ledgerFiles,
    errors: report.errors.map(() => ({message: 'Playwright runner error'})),
  }));
}

async function start() {
  const launcher = spawn(process.execPath, ['local.mjs'], {stdio: 'ignore'});
  const stopped = new Promise(resolve => launcher.once('close', resolve));
  try {
    const deadline = Date.now() + 180_000;
    while (!fs.existsSync(envFile) || await portalGet('/en') !== 200) {
      if (launcher.exitCode !== null || launcher.signalCode !== null || Date.now() >= deadline) {
        return startupFailure('CI fixture stack did not become ready');
      }
      await delay(1000);
    }
    try {
      await seedPasswordRanges();
    } catch {
      return startupFailure('Offline password-range fixtures did not load');
    }
    fs.writeFileSync(configFile, `
      import base from '/workspace/e2e/playwright.config.mjs';
      import { chromium } from '/workspace/e2e/node_modules/playwright/index.mjs';
      export default {...base, testDir: '/workspace/e2e', outputDir: '/tmp/artifacts',
        use: {...base.use, trace: 'off', screenshot: 'off', video: 'off',
          launchOptions: {...base.use.launchOptions, executablePath: chromium.executablePath()}}};
    `);
    const args = ['run.mjs', envFile, 'test', '--config=' + configFile,
                  '--project=pl-1440', '--reporter=json'];
    if (process.argv[1]) args.push('--', process.argv[1]);
    fs.mkdirSync(authDirectory, {mode: 0o700});
    // Workers import the recorder with the inherited environment. Keep ledger
    // hits on the writable tmpfs, separate from Playwright's cleaned outputDir.
    const ledgerDirectory = fs.mkdtempSync('/tmp/portal-ledger-');
    const child = spawn(process.execPath, args, {
      env: {...process.env, PORTAL_E2E_AUTH_DIRECTORY: authDirectory,
        PORTAL_E2E_LEDGER_HITS: ledgerDirectory},
      stdio: 'ignore',
    });
    const heartbeat = setInterval(keepStaffFixtureActive, 60_000);
    let code;
    try {
      code = await new Promise(resolve => child.once('close', resolve));
    } finally {
      clearInterval(heartbeat);
    }
    if (fs.existsSync(reportFile) && fs.statSync(reportFile).size <= 16 * 1024 * 1024) {
      publish(JSON.parse(fs.readFileSync(reportFile, 'utf8')), ledgerDirectory);
    }
    return code ?? 1;
  } finally {
    launcher.kill('SIGINT');
    await stopped;
  }
}
start().then(code => {process.exitCode = code;}, () => {process.exitCode = 1;});
"""


def safe_line(value, sensitive):
    for secret in sorted(sensitive, key=len, reverse=True):
        value = value.replace(secret, '[redacted]')
    return ''.join(char if char.isprintable() else ' ' for char in value)[:300]


def playwright_summary(result, sensitive):
    if not result.stdout:
        return False, ['Playwright did not produce a JSON report']
    try:
        report = json.loads(result.stdout)
    except (UnicodeError, json.JSONDecodeError):
        return False, ['Playwright produced an invalid JSON report']
    stats = report['stats']
    passed, failed, skipped = stats['expected'], stats['unexpected'] + stats['flaky'], stats['skipped']
    lines = [f'Playwright passed {passed}, failed {failed}, skipped {skipped}']
    ledger_files = report.get('ledgerFiles')
    if type(ledger_files) is int and ledger_files >= 0:
        lines.append(f'Playwright ledger JSONL files: {ledger_files}')

    skipped_files = {}

    def visit(suites):
        for suite in suites:
            for spec in suite.get('specs', []):
                where = spec.get('file', '?')
                for test in spec['tests']:
                    if test['status'] in ('unexpected', 'flaky'):
                        attempt = test['results'][-1] if test['results'] else {}
                        error = (attempt.get('error') or {}).get('message') or 'no assertion recorded'
                        first = next((line.strip() for line in error.splitlines() if line.strip()), '')
                        lines.append(safe_line(
                            f"{where}: {spec['title']} [{test['projectName']}] — {first}", sensitive))
                    elif test['status'] == 'skipped':
                        skipped_files[where] = skipped_files.get(where, 0) + 1
            visit(suite.get('suites', []))

    visit(report['suites'])
    for where, count in sorted(skipped_files.items()):
        lines.append(safe_line(f'skipped {count} in {where}', sensitive))
    for error in report.get('errors', []):
        first = next(iter(error.get('message', '').splitlines()), 'Playwright runner error')
        lines.append(safe_line(first, sensitive))
    tests_passed = result.returncode == 0 and passed > 0 and failed == skipped == 0 and not report.get('errors')
    has_ledger = type(ledger_files) is int and ledger_files > 0
    if tests_passed and not has_ledger:
        lines.append('Playwright produced no ledger evidence')
    return tests_passed and has_ledger, lines


@contextmanager
def qualification_database(directory):
    cleanup = ('rm', '--stop', '--force', '--volumes', 'browser-postgres')
    compose(directory, *cleanup, qualification=True)
    try:
        compose(directory, 'up', '-d', '--wait', '--wait-timeout', '90', 'browser-postgres',
                qualification=True)
        yield
    finally:
        compose(directory, *cleanup, qualification=True)


def playwright(directory, spec, sensitive):
    # Playwright takes positional file filters as regexes. Match the literal spec.
    result = test_container(directory, 'browser', '-e', BROWSER, '--', re.escape(spec),
                            REGISTRATION_POLICY.decode(), timeout=7200)
    if result is None:
        return False, ['Playwright timed out']
    return playwright_summary(result, sensitive)


def qualification_job(service):
    return f'{PROJECT}-qualification_{service}_job'


def remove_abandoned_jobs():
    for service in ('browser', 'pg-tests'):
        matching_jobs = ['docker', 'ps', '--all', '--quiet', '--no-trunc',
                         '--filter', f'name=^/{qualification_job(service)}$',
                         '--filter', f'label=com.docker.compose.project={PROJECT}-qualification',
                         '--filter', f'label=com.docker.compose.service={service}']
        ids = run(matching_jobs, output=True).splitlines()
        if ids:
            result = run(['docker', 'container', 'rm', '--force', *ids], check=False)
            # Compose --rm can win the race if the old job finishes here.
            if result.returncode and run(matching_jobs, output=True).strip():
                raise Refusal(f'could not remove abandoned staging {service} job')


def test_container(directory, service, *arguments, timeout=3600):
    name = qualification_job(service)
    try:
        return compose(directory, 'run', '--rm', '--no-deps', '-T', '--name', name,
                       service, *arguments, output=True, check=False, timeout=timeout,
                       qualification=True)
    except subprocess.TimeoutExpired:
        run(['docker', 'container', 'rm', '--force', name], check=False)
        return None


CREATE_TEST_ROLE = br"""
\getenv staging_password STAGING_TEST_PASSWORD
CREATE ROLE staging_tests LOGIN CREATEDB PASSWORD :'staging_password';
"""


def pg_tests(directory, crates, password, sensitive):
    compose(directory, 'exec', '-T', '-e', 'STAGING_TEST_PASSWORD', 'browser-postgres', 'psql',
            '-X', '-v', 'ON_ERROR_STOP=1', '-U', 'portal', '-d', 'postgres',
            data=CREATE_TEST_ROLE, env={'STAGING_TEST_PASSWORD': password}, qualification=True)
    lines, passed = [], True
    for crate in crates:
        compose(directory, 'exec', '-T', 'browser-postgres', 'createdb', '-U', 'portal',
                '-O', 'staging_tests', TEST_DB, qualification=True)
        try:
            result = test_container(directory, 'pg-tests', 'test', '--locked', '-p', crate)
            if result is None:
                lines.append(f'PG {crate} FAIL (timed out)')
                passed = False
                continue
            ok = result.returncode == 0
            lines.append(f'PG {crate} {"PASS" if ok else "FAIL"}')
            for line in result.stdout.decode('utf-8', errors='replace').splitlines():
                if match := CARGO_FAILURE.fullmatch(line):
                    lines.append(safe_line(f'  {match[1]}', sensitive))
            passed &= ok
        finally:
            compose(directory, 'exec', '-T', 'browser-postgres', 'dropdb', '-U', 'portal',
                    '--force', TEST_DB, qualification=True)
    return passed, lines


def pointer(name):
    path = ROOT / 'run' / name
    try:
        sha = path.read_text().strip()
    except FileNotFoundError:
        return None
    if not SHA_RE.fullmatch(sha):
        raise Refusal('invalid staging run pointer')
    return sha


def retain(sha):
    parent = ROOT / 'run'
    runs, incomplete = [], []
    for path in parent.iterdir():
        if not SHA_RE.fullmatch(path.name):
            continue
        try:
            runs.append(((path / 'status.json').stat().st_mtime_ns, path))
        except FileNotFoundError:
            incomplete.append(path)
    runs.sort(reverse=True)
    keep = {path.name for _, path in runs[:3]} | {
        sha, pointer('latest'), pointer('current'), active_qualification(),
    }
    for directory in [path for _, path in runs] + incomplete:
        old = directory.name
        if old in keep:
            continue
        for target in ('runtime', 'browser', 'builder'):
            image = image_tag(old, target)
            if run(['docker', 'image', 'inspect', image], check=False).returncode == 0:
                verify_image(image, old)
                run(['docker', 'image', 'rm', '--no-prune', image])
        # A deploy that failed after the pull leaves no evidence naming the image.
        image = f'{PORTAL_IMAGE}:{old}'
        if run(['docker', 'image', 'inspect', image], check=False).returncode == 0:
            run(['docker', 'image', 'rm', '--no-prune', image])
        checkout = ROOT / 'src' / old
        if checkout.exists():
            shutil.rmtree(checkout)
        with receipt_lock():
            shutil.rmtree(directory)


def attempt_directory(directory, attempt):
    if not ATTEMPT_RE.fullmatch(attempt):
        raise Refusal('invalid staging attempt pointer')
    return directory / 'attempts' / attempt


def publish_progress(directory, status):
    phase = status.get('reason', status['phase'])
    log = directory / 'progress.log'
    # A crash between the log and status writes can replay a terminal phase.
    if status['phase'] not in RESULT_CODES or optional_text(log).splitlines()[-1:] != [phase]:
        with log.open('a') as stream:
            stream.write(phase + '\n')
    write(directory / 'status.json', json.dumps(status) + '\n')


def progress(directory, sha, phase, attempt=None):
    status = {'sha': sha, 'phase': phase}
    if attempt:
        status.update(attempt)
        publish_progress(attempt_directory(directory, attempt['attempt']), status)
    publish_progress(directory, status)


def build_browser(directory, checkout, sha, crates, attempt=None):
    """Validate the browser inputs and build the image before the stack is replaced."""
    build_context(checkout, pg=bool(crates))
    progress(directory, sha, 'building browser', attempt)
    build(checkout, sha, 'browser')


def run_qualification(directory, checkout, sha, spec, crates, password, sensitive, summary,
                      attempt=None):
    remove_abandoned_jobs()
    progress(directory, sha, 'running Playwright', attempt)
    with qualification_database(directory):
        browser_ok, lines = playwright(directory, spec, sensitive)
    summary.extend(lines)
    if not crates:
        return browser_ok

    progress(directory, sha, 'building builder', attempt)
    build(checkout, sha, 'builder')
    progress(directory, sha, 'running PostgreSQL tests', attempt)
    with qualification_database(directory):
        pg_ok, lines = pg_tests(directory, crates, password, sensitive)
    summary.extend(lines)
    return browser_ok and pg_ok


def deploy(directory, sha, spec, crates, lock, attempt=None):
    summary = []
    outcome = 'failed'
    qualifying = ROOT / 'run' / 'qualifying'
    released = False
    sensitive = []
    try:
        progress(directory, sha, 'qualifying source', attempt)
        qualify(sha)
        checkout = source(sha)
        build_context(checkout, browser=False)
        require_capacity()
        production_idle()
        progress(directory, sha, 'building runtime', attempt)
        try:
            build(checkout, sha, 'runtime')
        finally:
            summary.extend(optional_text(directory / PORTAL_IMAGE_STATUS).splitlines())
        if spec != DEPLOY_ONLY:
            build_browser(directory, checkout, sha, crates, attempt)
            progress(directory, sha, 'checking browser provenance', attempt)
            browser_preflight(sha)
        progress(directory, sha, 'starting fresh staging stack', attempt)
        qualify(sha)
        production_idle()
        # Read the verified Git blob, avoiding host filesystem traversal through checkout links.
        sample_sql = git(checkout, 'show', f'{sha}:{SAMPLE_SQL}').encode()
        # A replay of the current SHA must preserve its configuration until
        # replacement is authorized, even if the branch moves during preparation.
        with tempfile.TemporaryDirectory(prefix='.prepare-', dir=directory) as temporary:
            prepared = Path(temporary)
            smtp_password, test_password, accounts, sensitive = configure(prepared, sha)
            require_known_operations(prepared, checkout, sha)
            require_catalog_build(prepared, checkout, sha)
            summary.extend(optional_text(prepared / STORE_STATUS).splitlines())
            replace_stack(directory, sha, smtp_password, accounts, sample_sql, prepared=prepared)
        outcome = 'passed'
        if spec == DEPLOY_ONLY:
            summary.append('Deployed without test runs')
        else:
            retain(sha)
            write(qualifying, sha + '\n')
            fcntl.flock(lock, fcntl.LOCK_UN)
            released = True
            if not run_qualification(directory, checkout, sha, spec, crates, test_password,
                                     sensitive, summary, attempt):
                outcome = 'failed'
    except Refusal as error:
        summary.append(str(error))
        outcome = 'failed'
    except Exception as error:
        # External tools and branch code can include credentials in errors.
        summary.append(f'Staging step failed ({type(error).__name__})')
        outcome = 'failed'
    if not released:
        try:
            retain(sha)
        except Exception as error:
            summary.append(f'Staging retention failed ({type(error).__name__})')
            outcome = 'failed'
    try:
        report = '\n'.join(safe_line(line, sensitive) for line in summary) + '\n'
        with receipt_lock():
            if attempt:
                write(attempt_directory(directory, attempt['attempt']) / 'summary.txt', report)
            write(directory / 'summary.txt', report)
            progress(directory, sha, outcome, attempt)
    finally:
        if released:
            qualifying.unlink(missing_ok=True)
    return outcome == 'passed'


def optional_text(path):
    try:
        return path.read_text()
    except FileNotFoundError:
        return ''


def reconcile_status(directory, live, attempt=None):
    legacy_path = directory / 'status.json'
    legacy = json.loads(optional_text(legacy_path) or '{}')
    selected = attempt or legacy.get('attempt')
    receipt = attempt_directory(directory, selected) if selected else directory
    status = json.loads((receipt / 'status.json').read_text()) if selected else legacy
    if not status:
        raise FileNotFoundError(legacy_path)
    mirrors_legacy = selected == legacy.get('attempt') and bool(legacy)
    if status['phase'] == 'interrupted' or (
            status['phase'] not in RESULT_CODES and not (live and mirrors_legacy)):
        status.update(phase='failed', reason='interrupted')
        publish_progress(receipt, status)
    if selected and mirrors_legacy and status['phase'] in RESULT_CODES and status != legacy:
        # Heal a worker interruption between publishing the result and its
        # rollback-compatible SHA projection.
        publish_progress(directory, status)
    return receipt, status


def live_state():
    try:
        lock = host_lock('stack.lock', 'stack replacement in progress', mode=fcntl.LOCK_SH)
    except Refusal:
        return None, False
    with lock:
        current = pointer('current')
        return current, bool(current and ready(ROOT / 'run' / current)
                             and pointer('current') == current)


def observe(command, selector=None):
    explicit_attempt = bool(selector and '.' in selector)
    sha, _, attempt = (selector or '').partition('.')
    # The workflow's bare status is a preflight for either launch mode.
    preflight = command == 'status' and selector is None
    with receipt_lock():
        # Probe the deployment slot first so the qualification probe covers handoff.
        deploying = preflight and lock_busy('deployment.lock')
        qualifying = preflight and lock_busy('qualification.lock')
        busy = deploying or qualifying
        if qualifying and not deploying:
            sha = pointer('qualifying')
        latest = pointer('latest')
        sha = sha or latest
        if sha is None:
            print('Staging work is still pending' if busy else 'No staging deployment')
            return 2
        directory = ROOT / 'run' / sha
        if selector and not explicit_attempt and os.environ.get(SSH_ENV) == '1':
            attempt = optional_text(directory / 'ssh-attempt').strip()
            if not attempt:
                print(f'No retained SSH staging attempt for {sha}')
                return 2
        try:
            live = sha == active_deployment() or sha == active_qualification()
            receipt, status = reconcile_status(directory, live, attempt or None)
        except FileNotFoundError:
            print(f'No retained staging deployment for {selector or sha}')
            return 3 if attempt else 2
        log = optional_text(receipt / 'progress.log') if command == 'logs' else ''
        summary = optional_text(receipt / 'summary.txt')

    result = RESULT_CODES.get(status['phase'], 2)
    if command == 'status':
        current, current_ready = live_state()
        print(json.dumps({'current_sha': current, 'ready': current_ready}))
        if selector and result == 0 and (current != sha or not current_ready):
            result = 1
    if command == 'status' or explicit_attempt:
        print(json.dumps(status))
    print(log, end='')
    print(summary, end='')
    return 2 if busy else result


def launch(sha, spec, crates):
    production_idle()
    with ExitStack() as locks:
        with receipt_lock():
            if spec != DEPLOY_ONLY:
                locks.enter_context(qualification_lock())
            lock = locks.enter_context(deploy_lock())
            parent = ROOT / 'run'
            parent.mkdir(exist_ok=True)
            qualifying = active_qualification() if spec == DEPLOY_ONLY else None
            if qualifying == sha:
                raise Refusal('this revision is already being qualified on staging')
            if any(path.name != sha and SHA_RE.fullmatch(path.name) for path in parent.glob(sha[:8] + '*')):
                raise Refusal('staging image tag collides with a retained SHA')
            for previous in dict.fromkeys((pointer('latest'), sha)):
                if previous and previous != qualifying:
                    try:
                        reconcile_status(parent / previous, live=False)
                    except FileNotFoundError:
                        pass
            if spec != DEPLOY_ONLY:
                (parent / 'qualifying').unlink(missing_ok=True)
            directory = parent / sha
            attempt = {'attempt': secrets.token_hex(16),
                       'mode': 'deploy-only' if spec == DEPLOY_ONLY else 'qualification'}
            attempt_directory(directory, attempt['attempt']).mkdir(parents=True)
            for filename in ('summary.txt', 'progress.log'):
                (directory / filename).unlink(missing_ok=True)
            progress(directory, sha, 'queued', attempt)
            if os.environ.get(SSH_ENV) == '1':
                write(directory / 'ssh-attempt', attempt['attempt'] + '\n')
            write(parent / 'latest', sha + '\n')
        if os.fork() != 0:
            # Closing the parent's descriptor leaves the child's flock held.
            print(f"Staging deployment queued for {sha}.{attempt['attempt']}", flush=True)
            return 0
        try:
            os.setsid()
            os.chdir(ROOT)
            with open(os.devnull, 'r+b') as null:
                for descriptor in (0, 1, 2):
                    os.dup2(null.fileno(), descriptor)
            os._exit(0 if deploy(directory, sha, spec, crates, lock, attempt) else 1)
        finally:
            os._exit(1)


def main(argv=None):
    command, sha, spec, crates = parse(sys.argv[1:] if argv is None else argv)
    if os.geteuid() != 0:
        print('host root required', file=sys.stderr)
        return 1
    os.umask(0o077)
    try:
        if command == 'refresh-fixtures':
            return refresh_fixtures()
        if command == 'remove-sample-data':
            return remove_sample_data(spec == '--apply')
        return launch(sha, spec, crates) if command == 'deploy' else observe(command, sha)
    except Refusal as error:
        print(str(error), file=sys.stderr)
        return 1
    except OSError as error:
        print(f'Staging host operation failed ({type(error).__name__})', file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main())
