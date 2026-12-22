# Portal coverage inventory

Source scan: `python3 e2e/inventory.py`. `{lang}` expands to pl and en in all four projects. Unprefixed aliases are retained separately. Source locations identify the owning router; route methods are retained in inventory.json. This inventory is provisional until the executed matrix is reconciled.

| Route | Module crate | Enabling flags | Actor | Spec + case | Result |
| --- | --- | --- | --- | --- | --- |
| `/admin/analytics` | admin | OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/analytics/creatures` | admin | OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/analytics/activity` | admin | OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/analytics/levels` | admin | OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/analytics/health` | admin | OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/analytics/economy` | admin | OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/analytics/economy/data` | admin | OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/analytics/health/data` | admin | OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/{lang}/bazaar/readiness` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/{lang}/bazaar` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/character-cases` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/character-cases/review` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/charts` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/charts/charts.css` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/charts/{file}` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/commerce/reconcile` | admin | OTERYN_ADMIN_PANEL, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_REFUNDS_ENABLED, OTERYN_WALLET_ENABLED | staff | pending | NOT_RUN |
| `/admin/commerce/reconciliation` | admin | OTERYN_ADMIN_PANEL, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_REFUNDS_ENABLED, OTERYN_WALLET_ENABLED | staff | pending | NOT_RUN |
| `/admin/commerce/reconciliation/{id}/resolve` | admin | OTERYN_ADMIN_PANEL, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_REFUNDS_ENABLED, OTERYN_WALLET_ENABLED | staff | pending | NOT_RUN |
| `/admin/commerce/reconciliation/{id}/retry-top-up` | admin | OTERYN_ADMIN_PANEL, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_REFUNDS_ENABLED, OTERYN_WALLET_ENABLED | staff | pending | NOT_RUN |
| `/admin/commerce` | admin | OTERYN_ADMIN_PANEL, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_REFUNDS_ENABLED, OTERYN_WALLET_ENABLED | staff | pending | NOT_RUN |
| `/admin/commerce/{action}` | admin | OTERYN_ADMIN_PANEL, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_REFUNDS_ENABLED, OTERYN_WALLET_ENABLED | staff | pending | NOT_RUN |
| `/admin/commerce/wallet` | admin | OTERYN_ADMIN_PANEL, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_REFUNDS_ENABLED, OTERYN_WALLET_ENABLED | staff | pending | NOT_RUN |
| `/admin/commerce/operation-status` | admin | OTERYN_ADMIN_PANEL, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_REFUNDS_ENABLED, OTERYN_WALLET_ENABLED | staff | pending | NOT_RUN |
| `/admin/commerce/approvals/{id}` | admin | OTERYN_ADMIN_PANEL, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_REFUNDS_ENABLED, OTERYN_WALLET_ENABLED | staff | pending | NOT_RUN |
| `/admin/commerce/cancellations/{id}` | admin | OTERYN_ADMIN_PANEL, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_REFUNDS_ENABLED, OTERYN_WALLET_ENABLED | staff | pending | NOT_RUN |
| `/admin/store-catalog` | admin | OTERYN_ADMIN_PANEL, OTERYN_LCFA_ENABLED, OTERYN_PANEL_PAYMENTS_ENABLED, OTERYN_PANEL_STORE_CATALOG_ENABLED, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_SHOP_ENABLED | staff | pending | NOT_RUN |
| `/admin/store-activation` | admin | OTERYN_ADMIN_PANEL, OTERYN_LCFA_ENABLED, OTERYN_PANEL_PAYMENTS_ENABLED, OTERYN_PANEL_STORE_CATALOG_ENABLED, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_SHOP_ENABLED | staff | pending | NOT_RUN |
| `/admin/payment-review` | admin | OTERYN_ADMIN_PANEL, OTERYN_PANEL_PAYMENTS_ENABLED, OTERYN_PANEL_STORE_CATALOG_ENABLED, OTERYN_PAYMENTS_ENABLED, OTERYN_REFUNDS_ENABLED | staff | pending | NOT_RUN |
| `/admin/console/players/retry` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/console/players` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/console/audit` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/console/access` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/console/approvals` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/monitoring/alerts` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/monitoring/alerts/ack` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/admin/console/approvals` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/console/capabilities` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/admin/console/characters/{world_id}/{character_id}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/console/commands/typed` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/commands/history` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/commands` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity/commands` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/commands/{id}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/commands/{id}/sudo` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/analytics/query-charts` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/console/enforcement` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/console/enforcement/step-up` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/console/integrity/flags` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity/flags/{id}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity/cases/{id}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity/watchlist` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity/watchlist/{id}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity/accounts/{id}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity/rules` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity/rules/{id}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity/rules/{id}/{action}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity/alerts` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/integrity/alerts/{id}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/admin/console/worlds` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/admin/console/worlds/drain` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/monitoring/logs` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/monitoring/logs.js` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/dashboard` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/worlds` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/nodes` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/database` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/agents` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/analytics-catalog` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/reports/{report}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/monitoring/nodes` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/commands/{request_id}/authorize-recovery` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/commands/{request_id}/authorize-replay` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/console/sanctions` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/console/sanctions/{id}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/console/worlds/daily` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_WORLD_DAILY_PUBLIC_ENABLED | staff | pending | NOT_RUN |
| `/{lang}/admin/console/worlds/{id}/ops` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/console/world-ops.js` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/control/approvals/{id}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, PORTAL_ADMIN_CONTROL_ENABLED | staff | pending | NOT_RUN |
| `/admin/control/step-up` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, PORTAL_ADMIN_CONTROL_ENABLED | staff | pending | NOT_RUN |
| `/console/commands/step-up` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, PORTAL_ADMIN_CONTROL_ENABLED | staff | pending | NOT_RUN |
| `/admin/data` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/data/{table}` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/data/{table}/row` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/data/{table}/insert` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/downloads` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/entitlements` | admin | OTERYN_ADMIN_PANEL, PRODUCTS_ENTITLEMENTS_GENERIC_LEDGER_ENABLED | staff | pending | NOT_RUN |
| `/admin/errors` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/errors/{id}` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/errors/{id}/resolve` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/errors/{id}/ignore` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/newsletter` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/newsletter/{id}` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/newsletter/{id}/test` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/newsletter/{id}/send` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/operational-mail` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/operational-mail/{id}` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/operations/statistics` | admin | OTERYN_ACCOUNT_EXPORT_ENABLED, OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_DOWNLOADS_ENABLED | staff | pending | NOT_RUN |
| `/admin/operations/rate-limits` | admin | OTERYN_ACCOUNT_EXPORT_ENABLED, OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_DOWNLOADS_ENABLED | staff | pending | NOT_RUN |
| `/admin/operations/rate-limits.csv` | admin | OTERYN_ACCOUNT_EXPORT_ENABLED, OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_DOWNLOADS_ENABLED | staff | pending | NOT_RUN |
| `/admin/operations/flags` | admin | OTERYN_ACCOUNT_EXPORT_ENABLED, OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_DOWNLOADS_ENABLED | staff | pending | NOT_RUN |
| `/admin/operations/health` | admin | OTERYN_ACCOUNT_EXPORT_ENABLED, OTERYN_ADMIN_ANALYTICS_INGEST, OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_DOWNLOADS_ENABLED | staff | pending | NOT_RUN |
| `/admin/players` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/players/{id}` | admin | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/staff-invites` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/staff-invites/{id}/revoke` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/staff-invites/{id}/retry` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/staff-invite` | admin | OTERYN_ADMIN_PANEL | anonymous/player | pending | NOT_RUN |
| `/{lang}/staff-invitation` | admin | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/status/notices` | admin | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/status` | admin | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/status/incidents/{id}` | admin | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/status/incidents.atom` | admin | always mounted | anonymous/player | pending | NOT_RUN |
| `/static/status/{asset}` | admin | always mounted | anonymous/player | pending | NOT_RUN |
| `/admin/status` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/status/incidents` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/status/incidents/{id}/update` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/status/incidents/{id}/resolve` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/status/maintenance` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/moderation/enforcement/{id}/step-up` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/moderation/enforcement/create` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/moderation/enforcement/appeals` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/support/tickets` | admin | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS | staff | pending | NOT_RUN |
| `/admin/moderation/reports` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/moderation/enforcement` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/support/tickets/{id}` | admin | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS | staff | pending | NOT_RUN |
| `/admin/moderation/reports/{id}` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/moderation/enforcement/{id}` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/system` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/system/data` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/admin/character-services` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/roles` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/mail-outbox` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/native-login` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/mail-outbox/retry` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/mail-outbox/retry-kind` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/mail-outbox/cancel` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/roles/invitations/{id}/revoke` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/public-projections` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/audit-evidence` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/incidents` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/incidents/{id}` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/incidents/assign` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED, OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, OTERYN_REPORTS_ENABLED, OTERYN_SUPPORT_TICKETS, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/admin/world-operations` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/world-operations/{id}` | admin | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/atlas/bestiary` | atlas | OTERYN_ATLAS_BESTIARY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/atlas/bestiary/{character}` | atlas | OTERYN_ATLAS_BESTIARY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/atlas/delivery` | atlas | always mounted | anonymous/player | pending | NOT_RUN |
| `/atlas/delivery.css` | atlas | always mounted | anonymous/player | pending | NOT_RUN |
| `/atlas/spawns-text/{lang}` | atlas | OTERYN_ATLAS_DELIVERY_ENABLED, OTERYN_ATLAS_ENABLED, OTERYN_ATLAS_SPAWNS_ENABLED, PORTAL_ATLAS_DELIVERY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/atlas/spawns` | atlas | OTERYN_ATLAS_DELIVERY_ENABLED, OTERYN_ATLAS_ENABLED, OTERYN_ATLAS_SPAWNS_ENABLED, PORTAL_ATLAS_DELIVERY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/atlas/private-markers` | atlas | OTERYN_ATLAS_DELIVERY_ENABLED, OTERYN_ATLAS_ENABLED, OTERYN_ATLAS_SPAWNS_ENABLED, PORTAL_ATLAS_DELIVERY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/atlas/private-markers/{id}` | atlas | OTERYN_ATLAS_DELIVERY_ENABLED, OTERYN_ATLAS_ENABLED, OTERYN_ATLAS_SPAWNS_ENABLED, PORTAL_ATLAS_DELIVERY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/atlas/map-reports` | atlas | OTERYN_ATLAS_DELIVERY_ENABLED, OTERYN_ATLAS_ENABLED, OTERYN_ATLAS_SPAWNS_ENABLED, PORTAL_ATLAS_DELIVERY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/atlas` | atlas | OTERYN_ATLAS_DELIVERY_ENABLED, OTERYN_ATLAS_ENABLED, PORTAL_ATLAS_DELIVERY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/atlas/{floor}/{x}/{y}` | atlas | OTERYN_ATLAS_DELIVERY_ENABLED, OTERYN_ATLAS_ENABLED, PORTAL_ATLAS_DELIVERY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/atlas/tiles/{version}/{floor}/{zoom}/{x}/{y}` | atlas | OTERYN_ATLAS_DELIVERY_ENABLED, OTERYN_ATLAS_ENABLED, PORTAL_ATLAS_DELIVERY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/bazaar/activity` | bazaar | OTERYN_BAZAAR_ACTIVITY_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/bazaar` | bazaar | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/bazaar` | bazaar | always mounted | owner | pending | NOT_RUN |
| `/{lang}/bazaar/{listing}` | bazaar | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/bazaar/sell` | bazaar | always mounted | owner | pending | NOT_RUN |
| `/{lang}/account/bazaar/{listing}/bids` | bazaar | always mounted | owner | pending | NOT_RUN |
| `/{lang}/bazaar/items` | bazaar | OTERYN_BAZAAR_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/bazaar/discovery` | bazaar | OTERYN_BAZAAR_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/bazaar/items/new` | bazaar | OTERYN_BAZAAR_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/bazaar/items/{listing}` | bazaar | OTERYN_BAZAAR_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/bazaar/{listing}/control` | bazaar | OTERYN_BAZAAR_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/bazaar/history` | bazaar | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/bazaar/history` | bazaar | always mounted | owner | pending | NOT_RUN |
| `/{lang}/bazaar/items/{id}` | bazaar | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/bazaar/items/{id}/{action}` | bazaar | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/bazaar/{listing}/report` | bazaar | always mounted | owner | pending | NOT_RUN |
| `/{lang}/bazaar/sellers/{seller}` | bazaar | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/bazaar/{listing}/promote` | bazaar | always mounted | owner | pending | NOT_RUN |
| `/{lang}/bazaar/readiness` | bazaar | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/bazaar/stats` | bazaar | OTERYN_BAZAAR_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/bazaar/stats/estimate` | bazaar | OTERYN_BAZAAR_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/bazaar/stats/compare` | bazaar | OTERYN_BAZAAR_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/characters/new` | characters | always mounted | owner | pending | NOT_RUN |
| `/{lang}/account/characters/requests/{operation}` | characters | always mounted | owner | pending | NOT_RUN |
| `/{lang}/account/characters/suggest` | characters | always mounted | owner | pending | NOT_RUN |
| `/{lang}/account/display` | characters | OTERYN_ACCOUNT_OVERVIEW_ENABLED, OTERYN_CHARACTER_PROFILES_ENABLED, OTERYN_LCFA_ENABLED, OTERYN_SHOP_ENABLED, PANEL_PREMIUM_PAYMENTS | owner | pending | NOT_RUN |
| `/deaths` | community | PORTAL_DEATHS_ENABLED, PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_WORLD_STATS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/deaths` | community | PORTAL_DEATHS_ENABLED, PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_WORLD_STATS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/characters/{name}/deaths` | community | PORTAL_DEATHS_ENABLED, PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_WORLD_STATS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/characters/{name}/deaths` | community | PORTAL_DEATHS_ENABLED, PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_WORLD_STATS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/characters/{name}/skills` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/characters/{name}/skills` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/characters/{name}/achievements` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED | owner | pending | NOT_RUN |
| `/account/characters/{name}/achievements` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/characters/{name}/equipment` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED | owner | pending | NOT_RUN |
| `/account/characters/{name}/equipment` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/characters/{name}/outfit` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED | owner | pending | NOT_RUN |
| `/account/characters/{name}/outfit` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED | owner | pending | NOT_RUN |
| `/guilds` | community | always mounted | anonymous/player | pending | NOT_RUN |
| `/guilds/{name}` | community | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/guilds` | community | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/guilds/{name}` | community | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/houses` | community | PORTAL_HOUSES_INGEST_ENABLED, PORTAL_PUBLIC_PROJECTIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/houses` | community | PORTAL_HOUSES_INGEST_ENABLED, PORTAL_PUBLIC_PROJECTIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/houses/{key}` | community | PORTAL_HOUSES_INGEST_ENABLED, PORTAL_PUBLIC_PROJECTIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/houses/{key}` | community | PORTAL_HOUSES_INGEST_ENABLED, PORTAL_PUBLIC_PROJECTIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/online` | community | PORTAL_ONLINE_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/online` | community | PORTAL_ONLINE_ENABLED | anonymous/player | pending | NOT_RUN |
| `/admin/{lang}/party` | community | OTERYN_ADMIN_PANEL, PORTAL_PARTY_ENABLED | staff | pending | NOT_RUN |
| `/admin/{lang}/party/{id}/moderate` | community | OTERYN_ADMIN_PANEL, PORTAL_PARTY_ENABLED | staff | pending | NOT_RUN |
| `/{lang}/party` | community | OTERYN_ADMIN_PANEL, PORTAL_PARTY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/party/{id}/report` | community | OTERYN_ADMIN_PANEL, PORTAL_PARTY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/party/{id}/remove` | community | OTERYN_ADMIN_PANEL, PORTAL_PARTY_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/characters` | community | PORTAL_CHARACTER_STATS_ENABLED, PORTAL_PUBLIC_RANKINGS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/characters/{name}` | community | PORTAL_CHARACTER_STATS_ENABLED, PORTAL_PUBLIC_RANKINGS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/rankings/loyalty/{world}` | community | PORTAL_CHARACTER_STATS_ENABLED, PORTAL_PUBLIC_RANKINGS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/rankings/{kind}` | community | PORTAL_PUBLIC_RANKINGS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/admin/referrals` | community | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/account/referrals` | community | always mounted | owner | pending | NOT_RUN |
| `/{lang}/referrals/{code}` | community | always mounted | anonymous/player | pending | NOT_RUN |
| `/today/data` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_WORLD_DAILY_INGEST_ENABLED, PORTAL_WORLD_DAILY_PUBLIC_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/today/data` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_WORLD_DAILY_INGEST_ENABLED, PORTAL_WORLD_DAILY_PUBLIC_ENABLED | anonymous/player | pending | NOT_RUN |
| `/today/widget` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_WORLD_DAILY_INGEST_ENABLED, PORTAL_WORLD_DAILY_PUBLIC_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/today/widget` | community | PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_WORLD_DAILY_INGEST_ENABLED, PORTAL_WORLD_DAILY_PUBLIC_ENABLED | anonymous/player | pending | NOT_RUN |
| `/admin/today` | community | OTERYN_ADMIN_PANEL, PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_WORLD_DAILY_INGEST_ENABLED, PORTAL_WORLD_DAILY_PUBLIC_ENABLED | staff | pending | NOT_RUN |
| `/admin/today/reconcile` | community | OTERYN_ADMIN_PANEL, PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_WORLD_DAILY_INGEST_ENABLED, PORTAL_WORLD_DAILY_PUBLIC_ENABLED | staff | pending | NOT_RUN |
| `/admin/{lang}/world-directories` | community | OTERYN_ADMIN_PANEL, PORTAL_GUILDS_ENABLED, PORTAL_HOUSES_SERVING_ENABLED, PORTAL_PUBLIC_PROJECTIONS_ENABLED | staff | pending | NOT_RUN |
| `/admin/world-status/{lang}/{world}` | community | OTERYN_ADMIN_PANEL, PORTAL_ONLINE_ENABLED, PORTAL_WORLDS_ENABLED | staff | pending | NOT_RUN |
| `/admin/world-status/{lang}/{world}/{incident}/resolve` | community | OTERYN_ADMIN_PANEL, PORTAL_ONLINE_ENABLED, PORTAL_WORLDS_ENABLED | staff | pending | NOT_RUN |
| `/worlds` | community | OTERYN_ADMIN_PANEL, PORTAL_ONLINE_ENABLED, PORTAL_WORLDS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/worlds` | community | OTERYN_ADMIN_PANEL, PORTAL_ONLINE_ENABLED, PORTAL_WORLDS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/api/v1/worlds` | community | OTERYN_ADMIN_PANEL, PORTAL_ONLINE_ENABLED, PORTAL_WORLDS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/worlds/{world}/uptime` | community | OTERYN_ADMIN_PANEL, PORTAL_ONLINE_ENABLED, PORTAL_WORLDS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/admin/announcements` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/announcements/create` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/announcements/{id}/edit` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/announcements/{id}/revisions` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/announcements/{id}/revisions/{source}/restore` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/announcements/{id}/preview/{lang}/{revision}` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/announcements/{id}` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/admin/discovery/pages/{id}` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/discovery/news/{id}` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/discovery/events/{id}` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/discovery/announcements/{id}` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/events/calendar/month` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/events/upcoming.ics` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/events/{slug}/event.ics` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/events` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/events/{slug}` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/events/{slug}` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/events` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/events/calendar.css` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/admin/events` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/events/create` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/events/{id}/edit` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/events/{id}/preview/{lang}/{revision}` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/events/{id}` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/events/{id}/status` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/media` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/media/{id}/content` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/media/{id}/thumbnail` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/media/{id}` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/media/{id}/delete` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/news/{slug}/discussion` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/news/{slug}/discussion/{id}/edit` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/admin/news/discussions` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/news/discussions/{id}` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/news` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/news` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/news/rss.xml` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/changelog` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/news/{slug}` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/news/media/{id}` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/news/{slug}` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/admin/news` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/news/create` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/news/{id}/edit` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/news/{id}/revisions` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/news/{id}/revisions/{source}/restore` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/news/{id}/preview/{lang}/{revision}` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/news/{id}` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/news/{id}/delete` | content | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/pages` | content | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS, PORTAL_WORLDS_ENABLED | staff | pending | NOT_RUN |
| `/admin/pages/{slug}/{lang}` | content | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS, PORTAL_WORLDS_ENABLED | staff | pending | NOT_RUN |
| `/admin/pages/{slug}/{lang}/revisions` | content | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS, PORTAL_WORLDS_ENABLED | staff | pending | NOT_RUN |
| `/admin/pages/{slug}/{lang}/revisions/{source}/restore` | content | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS, PORTAL_WORLDS_ENABLED | staff | pending | NOT_RUN |
| `/admin/pages/{slug}/preview/{lang}/{revision}` | content | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS, PORTAL_WORLDS_ENABLED | staff | pending | NOT_RUN |
| `/{lang}/pages/{slug}` | content | OTERYN_SUPPORT_TICKETS, PORTAL_WORLDS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/faq` | content | OTERYN_SUPPORT_TICKETS, PORTAL_WORLDS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/faq/{slug}` | content | OTERYN_SUPPORT_TICKETS, PORTAL_WORLDS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/start` | content | OTERYN_SUPPORT_TICKETS, PORTAL_WORLDS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/today` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/today` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/announcements/ticker` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/announcements/ticker` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/download` | downloads | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/start` | downloads | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/download/{channel}/{build}/{platform}/{architecture}` | downloads | always mounted | anonymous/player | pending | NOT_RUN |
| `/updates/{channel}/metadata/{filename}` | downloads | always mounted | anonymous/player | pending | NOT_RUN |
| `/updates/{channel}/policy-v1.json` | downloads | always mounted | anonymous/player | pending | NOT_RUN |
| `/updates/{channel}/targets/{*target}` | downloads | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/download/{platform}` | downloads | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/forum/profiles/{handle}` | forum | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/forum/actions/{action}` | forum | always mounted | anonymous/player | pending | NOT_RUN |
| `/forum-assets/forum.css` | forum | always mounted | anonymous/player | pending | NOT_RUN |
| `/forum-assets/forum.js` | forum | always mounted | anonymous/player | pending | NOT_RUN |
| `/admin/forum/actions/{action}` | forum | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/api/v1/game-auth/device-sessions` | gameauth | OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/oauth/authorize` | gameauth | always mounted | anonymous/player | pending | NOT_RUN |
| `/oauth/challenge` | gameauth | always mounted | anonymous/player | pending | NOT_RUN |
| `/oauth/token` | gameauth | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/panel/hirelings` | hirelings | PORTAL_HIRELINGS_ENABLED | owner | pending | NOT_RUN |
| `/register/abuse/challenge` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/register/abuse/challenge` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/register/abuse.js` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/notifications` | identity | OTERYN_ACCOUNT_LOGIN, OTERYN_LCFA_ENABLED, PORTAL_ACCOUNT_CLOSURE_ENABLED, PORTAL_ACCOUNT_TERMINATION_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/privacy/delete` | identity | OTERYN_ACCOUNT_LOGIN, OTERYN_LCFA_ENABLED, PORTAL_ACCOUNT_CLOSURE_ENABLED, PORTAL_ACCOUNT_TERMINATION_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/privacy/delete/cancel` | identity | OTERYN_ACCOUNT_LOGIN, OTERYN_LCFA_ENABLED, PORTAL_ACCOUNT_CLOSURE_ENABLED, PORTAL_ACCOUNT_TERMINATION_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/unsubscribe` | identity | OTERYN_ACCOUNT_LOGIN, OTERYN_LCFA_ENABLED, PORTAL_ACCOUNT_CLOSURE_ENABLED, PORTAL_ACCOUNT_TERMINATION_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/unsubscribe/confirm` | identity | OTERYN_ACCOUNT_LOGIN, OTERYN_LCFA_ENABLED, PORTAL_ACCOUNT_CLOSURE_ENABLED, PORTAL_ACCOUNT_TERMINATION_ENABLED | anonymous/player | pending | NOT_RUN |
| `/admin/account-closure` | identity | OTERYN_ACCOUNT_LOGIN, OTERYN_ADMIN_PANEL, OTERYN_LCFA_ENABLED, PORTAL_ACCOUNT_CLOSURE_ENABLED, PORTAL_ACCOUNT_TERMINATION_ENABLED | staff | pending | NOT_RUN |
| `/{lang}/account/sudo` | identity | OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED | owner | pending | NOT_RUN |
| `/account/sudo` | identity | OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/password/change` | identity | OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/password/change` | identity | OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/security` | identity | OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED | owner | pending | NOT_RUN |
| `/account/security` | identity | OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/security/native-devices` | identity | OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED | owner | pending | NOT_RUN |
| `/account/security/native-devices` | identity | OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/security/email` | identity | always mounted | owner | pending | NOT_RUN |
| `/account/security/email` | identity | always mounted | owner | pending | NOT_RUN |
| `/{lang}/account/security/email/manage` | identity | always mounted | owner | pending | NOT_RUN |
| `/account/security/email/manage` | identity | always mounted | owner | pending | NOT_RUN |
| `/{lang}/email-change/recover` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/email-change/recover` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/email-change/confirm/{token}` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/email-change/confirm/{token}` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/email-change/revert/{token}` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/email-change/revert/{token}` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/privacy/export` | identity | OTERYN_ACCOUNT_EXPORT_ENABLED, OTERYN_PLAYERDATA_JOURNAL_EXPORT_ENABLED | owner | pending | NOT_RUN |
| `/logout` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/logout` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/login` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/login` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/mfa/login` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/mfa/login` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/{lang}/mfa/challenge` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/mfa/challenge` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/{lang}/mfa/disable` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/mfa/disable` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/{lang}/mfa` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/mfa` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/{lang}/mfa/enroll` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/mfa/enroll` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/{lang}/mfa/confirm` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/mfa/confirm` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/{lang}/mfa/devices` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/mfa/devices` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/{lang}/mfa/manage` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/mfa/manage` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/{lang}/mfa/replace/confirm` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/mfa/replace/confirm` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/{lang}/mfa/native-devices` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS, OTERYN_PANEL_NATIVE_DEVICES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/mfa/native-devices` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS, OTERYN_PANEL_NATIVE_DEVICES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/mfa/oauth` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/mfa/oauth` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_MFA, OTERYN_ACCOUNT_RECOVERY_KEYS | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/passkeys` | identity | OTERYN_ACCOUNT_PASSKEYS | owner | pending | NOT_RUN |
| `/{lang}/account/passkeys/manage` | identity | OTERYN_ACCOUNT_PASSKEYS | owner | pending | NOT_RUN |
| `/{lang}/account/passkeys/register/start` | identity | OTERYN_ACCOUNT_PASSKEYS | owner | pending | NOT_RUN |
| `/{lang}/account/passkeys/register/finish` | identity | OTERYN_ACCOUNT_PASSKEYS | owner | pending | NOT_RUN |
| `/{lang}/account/passkeys/authenticate/start` | identity | OTERYN_ACCOUNT_PASSKEYS | owner | pending | NOT_RUN |
| `/{lang}/account/passkeys/authenticate/finish` | identity | OTERYN_ACCOUNT_PASSKEYS | owner | pending | NOT_RUN |
| `/{lang}/account/passkeys/{id}/remove` | identity | OTERYN_ACCOUNT_PASSKEYS | owner | pending | NOT_RUN |
| `/{lang}/account/privacy` | identity | OTERYN_ACCOUNT_PRIVACY_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/profile` | identity | OTERYN_ACCOUNT_LOGIN | owner | pending | NOT_RUN |
| `/{lang}/recovery-key` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/recovery-key` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/recovery-key` | identity | always mounted | owner | pending | NOT_RUN |
| `/account/recovery-key` | identity | always mounted | owner | pending | NOT_RUN |
| `/{lang}/account/recovery-key/confirm` | identity | always mounted | owner | pending | NOT_RUN |
| `/account/recovery-key/confirm` | identity | always mounted | owner | pending | NOT_RUN |
| `/{lang}/account/recovery-key/revoke` | identity | always mounted | owner | pending | NOT_RUN |
| `/account/recovery-key/revoke` | identity | always mounted | owner | pending | NOT_RUN |
| `/forgot-password` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/reset-password` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/forgot-password` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/reset-password` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/reset-password/{token}` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/reset-password/reissue/start` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/reset-password/reissue/confirm` | identity | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/security/wizard` | identity | OTERYN_SECURITY_WIZARD_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/sessions` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_LOGIN, OTERYN_ACCOUNT_PASSKEYS, OTERYN_ACCOUNT_SESSIONS | owner | pending | NOT_RUN |
| `/account/sessions` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_LOGIN, OTERYN_ACCOUNT_PASSKEYS, OTERYN_ACCOUNT_SESSIONS | owner | pending | NOT_RUN |
| `/{lang}/account/sessions/others` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_LOGIN, OTERYN_ACCOUNT_PASSKEYS, OTERYN_ACCOUNT_SESSIONS | owner | pending | NOT_RUN |
| `/account/sessions/others` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_LOGIN, OTERYN_ACCOUNT_PASSKEYS, OTERYN_ACCOUNT_SESSIONS | owner | pending | NOT_RUN |
| `/{lang}/account/sessions/all` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_LOGIN, OTERYN_ACCOUNT_PASSKEYS, OTERYN_ACCOUNT_SESSIONS | owner | pending | NOT_RUN |
| `/account/sessions/all` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_LOGIN, OTERYN_ACCOUNT_PASSKEYS, OTERYN_ACCOUNT_SESSIONS | owner | pending | NOT_RUN |
| `/{lang}/account/sessions/{id}` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_LOGIN, OTERYN_ACCOUNT_PASSKEYS, OTERYN_ACCOUNT_SESSIONS | owner | pending | NOT_RUN |
| `/account/sessions/{id}` | identity | OTERYN_ACCOUNT_CREDENTIALS, OTERYN_ACCOUNT_LOGIN, OTERYN_ACCOUNT_PASSKEYS, OTERYN_ACCOUNT_SESSIONS | owner | pending | NOT_RUN |
| `/{lang}/admin/roles/confirm` | identity | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/admin/moderation/enforcement/confirm` | identity | OTERYN_ADMIN_CONSOLE, OTERYN_ADMIN_PANEL, PORTAL_GAME_ENFORCEMENT_ENABLED | staff | pending | NOT_RUN |
| `/{lang}/collection` | minigames | OTERYN_COLLECTION_ENABLED, OTERYN_COLLECTION_JOURNAL_READ_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/collection/{character}` | minigames | OTERYN_COLLECTION_ENABLED, OTERYN_COLLECTION_JOURNAL_READ_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/collection/{character}/decks` | minigames | OTERYN_COLLECTION_ENABLED, OTERYN_COLLECTION_JOURNAL_READ_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/collection/{character}/cards/{id}/image` | minigames | OTERYN_COLLECTION_ENABLED, OTERYN_COLLECTION_JOURNAL_READ_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/collection/decks/{id}/battle` | minigames | OTERYN_COLLECTION_ENABLED, OTERYN_COLLECTION_JOURNAL_READ_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/collection/battles/{id}` | minigames | OTERYN_COLLECTION_ENABLED, OTERYN_COLLECTION_JOURNAL_READ_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/collection/battles/{id}/forfeit` | minigames | OTERYN_COLLECTION_ENABLED, OTERYN_COLLECTION_JOURNAL_READ_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/collection/decks/{id}/delete` | minigames | OTERYN_COLLECTION_ENABLED, OTERYN_COLLECTION_JOURNAL_READ_ENABLED | anonymous/player | pending | NOT_RUN |
| `/admin/collection/fixed-sets` | minigames | OTERYN_ADMIN_PANEL, OTERYN_COLLECTION_SETS_ENABLED | staff | pending | NOT_RUN |
| `/{lang}/collection-pvp` | minigames | OTERYN_COLLECTION_ENABLED, OTERYN_COLLECTION_JOURNAL_READ_ENABLED, OTERYN_COLLECTION_PVP_ENABLED, OTERYN_COLLECTION_SETS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/league` | minigames | OTERYN_LEAGUE_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/league/prediction` | minigames | OTERYN_LEAGUE_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/admin/pass/operator` | minigames | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/pass` | minigames | OTERYN_PREMIUM_ENABLED, OTERYN_SEASON_PASS_ENABLED, OTERYN_SEASON_PASS_REWARDS_ENABLED, OTERYN_SEASON_PASS_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/pass/{season}/buy` | minigames | OTERYN_PREMIUM_ENABLED, OTERYN_SEASON_PASS_ENABLED, OTERYN_SEASON_PASS_REWARDS_ENABLED, OTERYN_SEASON_PASS_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/pass/{season}/claim` | minigames | OTERYN_PREMIUM_ENABLED, OTERYN_SEASON_PASS_ENABLED, OTERYN_SEASON_PASS_REWARDS_ENABLED, OTERYN_SEASON_PASS_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/pass/{season}/progress` | minigames | OTERYN_PREMIUM_ENABLED, OTERYN_SEASON_PASS_ENABLED, OTERYN_SEASON_PASS_REWARDS_ENABLED, OTERYN_SEASON_PASS_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/puzzles` | minigames | OTERYN_DAILY_PUZZLES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/puzzles/{id}/answer` | minigames | OTERYN_DAILY_PUZZLES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/puzzles/{id}/image` | minigames | OTERYN_DAILY_PUZZLES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/admin/puzzles/publish` | minigames | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/panel/premium` | payments | PANEL_PREMIUM_PAYMENTS | owner | pending | NOT_RUN |
| `/{lang}/panel/payments` | payments | PANEL_PREMIUM_PAYMENTS | owner | pending | NOT_RUN |
| `/{lang}/panel/payments/receipts/{id}` | payments | PANEL_PREMIUM_PAYMENTS | owner | pending | NOT_RUN |
| `/api/v1/payments/provider-webhook` | payments | PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED | anonymous/player | pending | NOT_RUN |
| `/api/v1/account/summary` | player-api | always mounted | owner | pending | NOT_RUN |
| `/api/v1/feed` | player-api | always mounted | anonymous/player | pending | NOT_RUN |
| `/v1/client/directory` | player-api | always mounted | anonymous/player | pending | NOT_RUN |
| `/api/v1/game-auth/tickets` | player-api | always mounted | anonymous/player | pending | NOT_RUN |
| `/api/v1/game-auth/native-characters` | player-api | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/dashboard` | playerdata | always mounted | owner | pending | NOT_RUN |
| `/{lang}/account/journal/{character}/deaths` | playerdata | always mounted | owner | pending | NOT_RUN |
| `/{lang}/account/hunts` | playerdata | OTERYN_BAZAAR_ENABLED, OTERYN_PLAYERDATA_HUNTS_READ | owner | pending | NOT_RUN |
| `/{lang}/account/hunts/compare` | playerdata | OTERYN_BAZAAR_ENABLED, OTERYN_PLAYERDATA_HUNTS_READ | owner | pending | NOT_RUN |
| `/{lang}/account/hunts/journal/{character}` | playerdata | OTERYN_BAZAAR_ENABLED, OTERYN_PLAYERDATA_HUNTS_READ | owner | pending | NOT_RUN |
| `/{lang}/account/hunts/{id}` | playerdata | OTERYN_BAZAAR_ENABLED, OTERYN_PLAYERDATA_HUNTS_READ | owner | pending | NOT_RUN |
| `/{lang}/account/hunts/{id}/share` | playerdata | OTERYN_BAZAAR_ENABLED, OTERYN_PLAYERDATA_HUNTS_READ | owner | pending | NOT_RUN |
| `/static/playerdata/hunts.css` | playerdata | OTERYN_BAZAAR_ENABLED, OTERYN_PLAYERDATA_HUNTS_READ | anonymous/player | pending | NOT_RUN |
| `/admin/hunt-journal` | playerdata | OTERYN_ADMIN_PANEL, OTERYN_BAZAAR_ENABLED, OTERYN_PLAYERDATA_HUNTS_READ | staff | pending | NOT_RUN |
| `/{lang}/account/journal/items` | playerdata | OTERYN_BAZAAR_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/panel/items/{world}/{character}` | playerdata | OTERYN_BAZAAR_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/panel/history/{world}/{family}` | playerdata | OTERYN_BAZAAR_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/panel/history/{world}/{family}/{character}` | playerdata | OTERYN_BAZAAR_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/game-logins` | playerdata | OTERYN_ACCOUNT_SESSIONS, OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED, OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED | owner | pending | NOT_RUN |
| `/account/game-logins` | playerdata | OTERYN_ACCOUNT_SESSIONS, OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED, OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/atlas/places` | playerdata | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/atlas/places/participation` | playerdata | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/journal` | playerdata | OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED, OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/journal/goals/{goal}` | playerdata | OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED, OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/journal/status` | playerdata | OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED, OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/journal/reminders` | playerdata | OTERYN_JOURNAL_REPORTS_ENABLED | owner | pending | NOT_RUN |
| `/journal-reminders/worker.js` | playerdata | OTERYN_JOURNAL_REPORTS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/journal/reports` | playerdata | OTERYN_JOURNAL_REPORTS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/journal/reports/notes` | playerdata | OTERYN_JOURNAL_REPORTS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/journal/reports/notes/export` | playerdata | OTERYN_JOURNAL_REPORTS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/journal/reports/email` | playerdata | OTERYN_JOURNAL_REPORTS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/journal/reports/weekly-note` | playerdata | OTERYN_JOURNAL_REPORTS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/journal/reports/weekly-note/export` | playerdata | OTERYN_JOURNAL_REPORTS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/stats/characters/{id}/{tab}` | stats | PORTAL_CHARACTER_STATS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/stats/compare` | stats | PORTAL_CHARACTER_STATS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/stats/guilds` | stats | PORTAL_GUILD_STATS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/stats/guilds` | stats | PORTAL_GUILD_STATS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/stats/rankings/{kind}` | stats | PORTAL_GROWTH_RANKINGS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/api/v1/stats/watches` | stats | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/stats-watches` | stats | PORTAL_CHARACTER_STATS_ENABLED, PORTAL_GROWTH_RANKINGS_ENABLED, PORTAL_GUILD_STATS_ENABLED, PORTAL_STATS_WATCHES_ENABLED, PORTAL_WORLD_STATS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/stats` | stats | PORTAL_CHARACTER_STATS_ENABLED, PORTAL_GROWTH_RANKINGS_ENABLED, PORTAL_GUILD_STATS_ENABLED, PORTAL_STATS_WATCHES_ENABLED, PORTAL_WORLD_STATS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/stats/world` | stats | OTERYN_CHARACTER_PROFILES_ENABLED, PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_STATS_WORLD_TOTALS_ENABLED, PORTAL_WORLD_STATS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/stats/world` | stats | OTERYN_CHARACTER_PROFILES_ENABLED, PORTAL_PUBLIC_PROJECTIONS_ENABLED, PORTAL_STATS_WORLD_TOTALS_ENABLED, PORTAL_WORLD_STATS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/shop/authorize-auction/{listing}` | store | OTERYN_LCFA_ENABLED, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_SHOP_ENABLED, OTERYN_SHOP_TEST_PAYMENTS_ENABLED, OTERYN_SHOP_TOP_UPS_ENABLED, OTERYN_SHOP_TRANSFERS_ENABLED, OTERYN_STORE_CODES_ENABLED, OTERYN_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/shop/test-checkout/{intent}` | store | OTERYN_LCFA_ENABLED, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_SHOP_ENABLED, OTERYN_SHOP_TEST_PAYMENTS_ENABLED, OTERYN_SHOP_TOP_UPS_ENABLED, OTERYN_SHOP_TRANSFERS_ENABLED, OTERYN_STORE_CODES_ENABLED, OTERYN_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/shop` | store | OTERYN_LCFA_ENABLED, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_SHOP_ENABLED, OTERYN_SHOP_TEST_PAYMENTS_ENABLED, OTERYN_SHOP_TOP_UPS_ENABLED, OTERYN_SHOP_TRANSFERS_ENABLED, OTERYN_STORE_CODES_ENABLED, OTERYN_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/shop/coins` | store | OTERYN_LCFA_ENABLED, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_SHOP_ENABLED, OTERYN_SHOP_TEST_PAYMENTS_ENABLED, OTERYN_SHOP_TOP_UPS_ENABLED, OTERYN_SHOP_TRANSFERS_ENABLED, OTERYN_STORE_CODES_ENABLED, OTERYN_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/shop/history` | store | OTERYN_LCFA_ENABLED, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_SHOP_ENABLED, OTERYN_SHOP_TEST_PAYMENTS_ENABLED, OTERYN_SHOP_TOP_UPS_ENABLED, OTERYN_SHOP_TRANSFERS_ENABLED, OTERYN_STORE_CODES_ENABLED, OTERYN_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/shop/history/redemptions` | store | OTERYN_LCFA_ENABLED, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_SHOP_ENABLED, OTERYN_SHOP_TEST_PAYMENTS_ENABLED, OTERYN_SHOP_TOP_UPS_ENABLED, OTERYN_SHOP_TRANSFERS_ENABLED, OTERYN_STORE_CODES_ENABLED, OTERYN_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/shop/transfer` | store | OTERYN_LCFA_ENABLED, OTERYN_PAYMENTS_ENABLED, OTERYN_PREMIUM_ENABLED, OTERYN_SHOP_ENABLED, OTERYN_SHOP_TEST_PAYMENTS_ENABLED, OTERYN_SHOP_TOP_UPS_ENABLED, OTERYN_SHOP_TRANSFERS_ENABLED, OTERYN_STORE_CODES_ENABLED, OTERYN_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/shop/entitlements` | store | PRODUCTS_ENTITLEMENTS_GENERIC_LEDGER_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/store-orders` | store | OTERYN_PANEL_STORE_ORDERS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/store-orders/{id}` | store | OTERYN_PANEL_STORE_ORDERS_ENABLED | owner | pending | NOT_RUN |
| `/__test/payments/webhook` | store | OTERYN_PAYMENTS_ENABLED, OTERYN_SHOP_ENABLED, OTERYN_SHOP_TEST_PAYMENTS_ENABLED, OTERYN_SHOP_TOP_UPS_ENABLED, OTERYN_WALLET_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/support/appeals` | support | always mounted | owner | pending | NOT_RUN |
| `/{lang}/support/appeals/{id}` | support | always mounted | owner | pending | NOT_RUN |
| `/{lang}/account/sanctions` | support | OTERYN_ADMIN_PANEL | owner | pending | NOT_RUN |
| `/{lang}/account/sanctions/{id}` | support | OTERYN_ADMIN_PANEL | owner | pending | NOT_RUN |
| `/{lang}/account/sanctions/{id}/acknowledge` | support | OTERYN_ADMIN_PANEL | owner | pending | NOT_RUN |
| `/{lang}/account/sanctions/{id}/appeal` | support | OTERYN_ADMIN_PANEL | owner | pending | NOT_RUN |
| `/{lang}/support/reports` | support | OTERYN_REPORTS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/support/reports/create` | support | OTERYN_REPORTS_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/support/reports/{id}` | support | OTERYN_REPORTS_ENABLED | owner | pending | NOT_RUN |
| `/static/css/support-tickets.css` | support | OTERYN_SUPPORT_TICKETS | anonymous/player | pending | NOT_RUN |
| `/{lang}/support/tickets` | support | OTERYN_SUPPORT_TICKETS | owner | pending | NOT_RUN |
| `/{lang}/support/tickets/create` | support | OTERYN_SUPPORT_TICKETS | owner | pending | NOT_RUN |
| `/{lang}/support/tickets/{id}` | support | OTERYN_SUPPORT_TICKETS | owner | pending | NOT_RUN |
| `/{lang}/support/tickets/{id}/attachments` | support | OTERYN_SUPPORT_TICKETS | owner | pending | NOT_RUN |
| `/{lang}/support/tickets/{id}/attachments/{attachment}` | support | OTERYN_SUPPORT_TICKETS | owner | pending | NOT_RUN |
| `/{lang}/support/tickets/{id}/read` | support | OTERYN_SUPPORT_TICKETS | owner | pending | NOT_RUN |
| `/{lang}/support/tickets/{id}/reply` | support | OTERYN_SUPPORT_TICKETS | owner | pending | NOT_RUN |
| `/{lang}/support/tickets/{id}/status` | support | OTERYN_SUPPORT_TICKETS | owner | pending | NOT_RUN |
| `/{lang}/admin/support/tickets` | support | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS | staff | pending | NOT_RUN |
| `/{lang}/admin/support/tickets/{id}` | support | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS | staff | pending | NOT_RUN |
| `/{lang}/admin/support/tickets/{id}/attachments` | support | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS | staff | pending | NOT_RUN |
| `/{lang}/admin/support/tickets/{id}/attachments/{attachment}` | support | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS | staff | pending | NOT_RUN |
| `/{lang}/admin/support/tickets/{id}/reply` | support | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS | staff | pending | NOT_RUN |
| `/{lang}/admin/support/tickets/{id}/status` | support | OTERYN_ADMIN_PANEL, OTERYN_SUPPORT_TICKETS | staff | pending | NOT_RUN |
| `/{code}/start` | web | OTERYN_DOWNLOADS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{code}/download` | web | OTERYN_DOWNLOADS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{code}/download/{channel}` | web | OTERYN_DOWNLOADS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/favicon.ico` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/` | web | OTERYN_CHARACTER_PROFILES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/healthz` | web | OTERYN_CHARACTER_PROFILES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/readyz` | web | OTERYN_CHARACTER_PROFILES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/account/consents` | web | OTERYN_CHARACTER_PROFILES_ENABLED | owner | pending | NOT_RUN |
| `/account` | web | OTERYN_CHARACTER_PROFILES_ENABLED | owner | pending | NOT_RUN |
| `/account/badges` | web | OTERYN_CHARACTER_PROFILES_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/badges` | web | OTERYN_CHARACTER_PROFILES_ENABLED | owner | pending | NOT_RUN |
| `/account/characters/{name}/profile` | web | OTERYN_CHARACTER_PROFILES_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/characters/{name}/profile` | web | OTERYN_CHARACTER_PROFILES_ENABLED | owner | pending | NOT_RUN |
| `/{lang}/account/characters/{character}/services` | web | OTERYN_CHARACTER_PROFILES_ENABLED | owner | pending | NOT_RUN |
| `/metrics` | web | OTERYN_ADMIN_CONSOLE, PORTAL_ADMIN_CONTROL_ENABLED | anonymous/player | pending | NOT_RUN |
| `/email-change/confirm/{token}` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/email-change/revert/{token}` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/register` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/register` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/register/check-inbox` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/register/check-inbox` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/verify-email` | web | OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED, PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/verify-email` | web | OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED, PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/verify-email/resend` | web | OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED, PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/verify-email/resend` | web | OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED, PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/verify-email/correct` | web | OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED, PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/verify-email/correct` | web | OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED, PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/search` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/search` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/robots.txt` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/sitemap.xml` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/sitemap-wiki.xml` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/language/{lang}` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/static/thais/shop-pl.html` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/static/thais/shop-en.html` | web | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/wiki/calculators` | wiki | PORTAL_CALCULATORS_ENABLED | anonymous/player | pending | NOT_RUN |
| `/wiki/{kind}/{key}` | wiki | PORTAL_WIKI_ENTITIES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/wiki/{kind}` | wiki | PORTAL_WIKI_ENTITIES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/wiki/{kind}/{key}` | wiki | PORTAL_WIKI_ENTITIES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/wiki/{kind}` | wiki | PORTAL_WIKI_ENTITIES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/{lang}/wiki/places` | wiki | PORTAL_WIKI_PLACES_ENABLED | anonymous/player | pending | NOT_RUN |
| `/wiki` | wiki | OTERYN_ADMIN_PANEL | anonymous/player | pending | NOT_RUN |
| `/wiki/search` | wiki | OTERYN_ADMIN_PANEL | anonymous/player | pending | NOT_RUN |
| `/wiki/articles/{slug}` | wiki | OTERYN_ADMIN_PANEL | anonymous/player | pending | NOT_RUN |
| `/wiki/{slug}` | wiki | OTERYN_ADMIN_PANEL | anonymous/player | pending | NOT_RUN |
| `/{lang}/wiki` | wiki | OTERYN_ADMIN_PANEL | anonymous/player | pending | NOT_RUN |
| `/{lang}/wiki/search` | wiki | OTERYN_ADMIN_PANEL | anonymous/player | pending | NOT_RUN |
| `/{lang}/wiki/articles/{slug}` | wiki | OTERYN_ADMIN_PANEL | anonymous/player | pending | NOT_RUN |
| `/admin/wiki` | wiki | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/wiki/articles/create` | wiki | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/wiki/articles` | wiki | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/wiki/articles/{id}/edit` | wiki | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/wiki/articles/{id}` | wiki | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/wiki/articles/{id}/revisions` | wiki | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/wiki/articles/{id}/preview/{lang}` | wiki | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/wiki/articles/{id}/revisions/{source}/restore` | wiki | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/wiki/articles/{id}/{action}` | wiki | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/wiki/game-evidence` | wiki | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/world` | world | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/world/import` | world | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/world/catalog/authorize` | world | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/world/achievement-catalogue` | world | OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/{lang}/rules` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/server-information` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/legal/terms` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/legal/privacy` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/legal/cookies` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/support/report-a-bug` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/help` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/{lang}/support` | content | always mounted | anonymous/player | pending | NOT_RUN |
| `/api/v1/game-auth/device-sessions/native-characters` | gameauth | always mounted | anonymous/player | pending | NOT_RUN |
| `/api/v1/game-auth/device-sessions/tickets` | gameauth | always mounted | anonymous/player | pending | NOT_RUN |
| `/api/v1/game-auth/device-sessions/revoke` | gameauth | always mounted | anonymous/player | pending | NOT_RUN |
| `/api/v1/game-auth/device-sessions/{*rest}` | gameauth | always mounted | anonymous/player | pending | NOT_RUN |
| `/admin/analytics/data` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/analytics/creatures/data` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/analytics/activity/data` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |
| `/admin/analytics/levels/data` | admin | OTERYN_ADMIN_ANALYTICS_PRESENT, OTERYN_ADMIN_PANEL | staff | pending | NOT_RUN |

## Registry sections

| Section | Route | Group | Module | Footer | Result |
| --- | --- | --- | --- | --- | --- |
| account-security | `password/change` | Account | identity | False | NOT_RUN |
| account-mfa | `mfa` | Account | identity | False | NOT_RUN |
| account-remembered-devices | `mfa#remembered-devices` | Account | identity | False | NOT_RUN |
| account-email-change | `account/security/email` | Account | identity | False | NOT_RUN |
| account-passkeys | `account/passkeys/manage` | Account | identity | False | NOT_RUN |
| account-sessions | `account/sessions` | Account | identity | False | NOT_RUN |
| account-privacy | `account/privacy` | Account | identity | False | NOT_RUN |
| account-closure | `account/privacy/delete` | Account | identity | False | NOT_RUN |
| account-export | `account/privacy/export?start=true` | Account | identity | False | NOT_RUN |
| account-native-devices | `account/security/native-devices` | Account | identity | False | NOT_RUN |
| account-overview | `/account` | Account | identity | False | NOT_RUN |
| account-wizard | `account/security/wizard` | Account | identity | False | NOT_RUN |
| account-recovery-key | `account/recovery-key` | Account | identity | False | NOT_RUN |
| account-notifications | `account/notifications` | Account | identity | False | NOT_RUN |
| account-consents | `account/consents` | Account | identity | False | NOT_RUN |
| account-export-confirmation | `account/privacy/export` | Account | identity | False | NOT_RUN |
| create-character | `account/characters/new` | Account | characters | False | NOT_RUN |
| account-badges | `account/badges` | Account | characters | False | NOT_RUN |
| account-display | `account/display` | Account | characters | False | NOT_RUN |
| shop | `shop` | Play | store | False | NOT_RUN |
| start | `start` | Play | content | True | NOT_RUN |
| faq | `faq` | Community | content | True | NOT_RUN |
| news | `news` | Community | content | True | NOT_RUN |
| events | `events` | Community | content | False | NOT_RUN |
| support | `support/report-a-bug` | Community | content | True | NOT_RUN |
| privacy | `legal/privacy` | Account | content | True | NOT_RUN |
| terms | `legal/terms` | Account | content | True | NOT_RUN |
| today | `today` | Community | content | False | NOT_RUN |
| rules | `rules` | World | content | False | NOT_RUN |
| server | `server-information` | World | content | False | NOT_RUN |
| wiki | `wiki` | World | wiki | True | NOT_RUN |
| creatures | `wiki/creatures` | World | wiki | False | NOT_RUN |
| calculators | `wiki/calculators` | World | wiki | False | NOT_RUN |
| wiki-places | `wiki/places` | World | wiki | False | NOT_RUN |
| worlds | `worlds` | World | community | False | NOT_RUN |
| online | `online` | Community | community | False | NOT_RUN |
| rankings | `rankings/experience` | Community | community | False | NOT_RUN |
| party | `party` | Community | community | False | NOT_RUN |
| guilds | `guilds` | Community | community | False | NOT_RUN |
| houses | `houses` | World | community | False | NOT_RUN |
| deaths | `deaths` | Community | community | False | NOT_RUN |
| characters | `characters` | Community | community | False | NOT_RUN |
| account-referrals | `account/referrals` | Account | community | False | NOT_RUN |
| world-stats | `stats/world` | World | stats | False | NOT_RUN |
| guild-stats | `stats/guilds` | Community | stats | False | NOT_RUN |
| growth-rankings | `stats/rankings/yesterday` | Community | stats | False | NOT_RUN |
| compare | `stats/compare` | Community | stats | False | NOT_RUN |
| stats-readiness | `stats` | World | stats | False | NOT_RUN |
| stats-watch-access | `account/stats-watches` | Account | stats | False | NOT_RUN |
| atlas | `atlas` | World | atlas | False | NOT_RUN |
| delivery | `atlas/delivery` | World | atlas | False | NOT_RUN |
| league | `league` | Play | minigames | False | NOT_RUN |
| puzzles | `puzzles` | Play | minigames | False | NOT_RUN |
| collection | `collection` | Play | minigames | False | NOT_RUN |
| pass | `pass` | Play | minigames | False | NOT_RUN |
| collection-pvp | `collection-pvp` | Play | minigames | False | NOT_RUN |
| hirelings | `panel/hirelings` | Account | hirelings | False | NOT_RUN |
| hunts | `account/hunts` | Account | playerdata | False | NOT_RUN |
| reports | `account/journal/reports` | Account | playerdata | False | NOT_RUN |
| logins | `account/game-logins` | Account | playerdata | False | NOT_RUN |
| places | `atlas/places` | World | playerdata | False | NOT_RUN |
| item-journal | `account/journal/items` | Account | playerdata | False | NOT_RUN |
| weekly-notes | `account/journal/reports/weekly-note` | Account | playerdata | False | NOT_RUN |
| player-journal | `account/journal` | Account | playerdata | False | NOT_RUN |
| account-dashboard | `account/dashboard` | Account | playerdata | False | NOT_RUN |
| premium | `panel/premium` | Account | payments | False | NOT_RUN |
| payments | `panel/payments` | Account | payments | False | NOT_RUN |
| sandbox-coin-checkout | `panel/payments/coin-checkout` | Account | payments | False | NOT_RUN |
| tickets | `support/tickets` | Account | support | False | NOT_RUN |
| appeals | `support/appeals` | Account | support | False | NOT_RUN |
| sanctions | `account/sanctions` | Account | support | False | NOT_RUN |
| abuse-reports | `support/reports` | Account | support | False | NOT_RUN |
| bazaar | `bazaar` | World | bazaar | False | NOT_RUN |
| account-bazaar | `account/bazaar` | Account | bazaar | False | NOT_RUN |
