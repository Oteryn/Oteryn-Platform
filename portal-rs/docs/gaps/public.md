| ID | Gap | Severity | Effort | Dependencies | Evidence |
| --- | --- | --- | --- | --- | --- |
| [PUBLIC-01](#public-01) | Game release to Atlas tile publication | blocker-for-launch | L | Game: yes. Owner: yes, release qualification. | [portal-rs/crates/atlas/src/tiles.rs:32](../../../portal-rs/crates/atlas/src/tiles.rs#L32) · [portal-rs/crates/atlas/src/tiles.rs:102](../../../portal-rs/crates/atlas/src/tiles.rs#L102) · [portal-rs/crates/atlas/src/web.rs:249](../../../portal-rs/crates/atlas/src/web.rs#L249) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:619](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L619) |
| [PUBLIC-02](#public-02) | Sprite generation and wiki thumbnails | important | L | Game: yes, pinned assets and mappings. Owner: release qualification. | [portal-rs/crates/world/src/sprites/SOURCE.md:25](../../../portal-rs/crates/world/src/sprites/SOURCE.md#L25) · [portal-rs/crates/atlas/src/delivery/http.rs:305](../../../portal-rs/crates/atlas/src/delivery/http.rs#L305) · [portal-rs/templates/wiki/entity.html:5](../../../portal-rs/templates/wiki/entity.html#L5) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:802](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L802) |
| [PUBLIC-03](#public-03) | Wiki entity pages omit world relations and type-specific facts | important | L | Game: yes, for facts absent from the qualified publication. Owner: no. | [portal-rs/crates/wiki/src/entities.rs:658](../../../portal-rs/crates/wiki/src/entities.rs#L658) · [portal-rs/crates/wiki/src/entities.rs:694](../../../portal-rs/crates/wiki/src/entities.rs#L694) · [portal-rs/templates/wiki/entity.html:5](../../../portal-rs/templates/wiki/entity.html#L5) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:625](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L625) |
| [PUBLIC-04](#public-04) | Wiki places is unavailable outside sample mode | important | L | Game: yes, pace and sharing authority. Owner: yes, public aggregate and report policy. | [portal-rs/crates/wiki/src/places/mod.rs:1](../../../portal-rs/crates/wiki/src/places/mod.rs#L1) · [portal-rs/crates/wiki/src/places/mod.rs:43](../../../portal-rs/crates/wiki/src/places/mod.rs#L43) · [portal-rs/crates/wiki/src/places/mod.rs:84](../../../portal-rs/crates/wiki/src/places/mod.rs#L84) · [portal-rs/crates/wiki/src/places/mod.rs:104](../../../portal-rs/crates/wiki/src/places/mod.rs#L104) · [portal-rs/crates/wiki/src/navigation.rs:24](../../../portal-rs/crates/wiki/src/navigation.rs#L24) |
| [PUBLIC-05](#public-05) | Bestiary and boss character map has no configured progress source | important | L | Game: yes, qualified G-11 progress and matching definitions. Owner: rollout. | [portal-rs/crates/atlas/src/bestiary/web.rs:60](../../../portal-rs/crates/atlas/src/bestiary/web.rs#L60) · [portal-rs/crates/atlas/src/bestiary/web.rs:75](../../../portal-rs/crates/atlas/src/bestiary/web.rs#L75) · [portal-rs/crates/atlas/src/bestiary/web.rs:337](../../../portal-rs/crates/atlas/src/bestiary/web.rs#L337) · [portal-rs/bin/oteryn-portal/src/main.rs:520](../../../portal-rs/bin/oteryn-portal/src/main.rs#L520) |
| [PUBLIC-06](#public-06) | Atlas discovery is NPC-only | important | L | Game: yes, for missing public spatial facts. Owner: no. | [portal-rs/crates/atlas/src/web.rs:277](../../../portal-rs/crates/atlas/src/web.rs#L277) · [portal-rs/crates/atlas/src/web.rs:433](../../../portal-rs/crates/atlas/src/web.rs#L433) · [portal-rs/static/atlas/viewer.js:59](../../../portal-rs/static/atlas/viewer.js#L59) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:534](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L534) |
| [PUBLIC-07](#public-07) | Atlas spawn labels and game-version share URLs are incomplete | important | M | Game: no for URL behavior. Owner: no. | [portal-rs/static/atlas/viewer.js:59](../../../portal-rs/static/atlas/viewer.js#L59) · [portal-rs/static/atlas/viewer.js:72](../../../portal-rs/static/atlas/viewer.js#L72) · [portal-rs/static/atlas/viewer.js:240](../../../portal-rs/static/atlas/viewer.js#L240) · [portal-rs/crates/atlas/src/web.rs:246](../../../portal-rs/crates/atlas/src/web.rs#L246) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:517](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L517) |
| [PUBLIC-08](#public-08) | Atlas and wiki links ignore the effective publication gates | important | M | Game: no. Owner: yes if the surfaces should read different catalogues. | [portal-rs/crates/atlas/src/web.rs:277](../../../portal-rs/crates/atlas/src/web.rs#L277) · [portal-rs/static/atlas/viewer.js:64](../../../portal-rs/static/atlas/viewer.js#L64) · [portal-rs/crates/wiki/src/entities.rs:54](../../../portal-rs/crates/wiki/src/entities.rs#L54) · [portal-rs/crates/wiki/src/entities.rs:641](../../../portal-rs/crates/wiki/src/entities.rs#L641) · [portal-rs/crates/atlas/src/delivery/http.rs:53](../../../portal-rs/crates/atlas/src/delivery/http.rs#L53) |
| [PUBLIC-09](#public-09) | Atlas phone drawers and fallback map affordances | important | M | Game: no. Owner: no. | [portal-rs/templates/atlas/page.html:32](../../../portal-rs/templates/atlas/page.html#L32) · [portal-rs/static/atlas/viewer.css:1](../../../portal-rs/static/atlas/viewer.css#L1) · [portal-rs/static/atlas/viewer.js:8](../../../portal-rs/static/atlas/viewer.js#L8) · [portal-rs/static/atlas/viewer.js:149](../../../portal-rs/static/atlas/viewer.js#L149) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:538](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L538) |
| [PUBLIC-10](#public-10) | Delivery map status and stylesheet on degraded paths | important | S | Game: no. Owner: no. | [portal-rs/crates/atlas/src/delivery/http.rs:48](../../../portal-rs/crates/atlas/src/delivery/http.rs#L48) · [portal-rs/crates/atlas/src/delivery/http.rs:114](../../../portal-rs/crates/atlas/src/delivery/http.rs#L114) · [portal-rs/crates/atlas/src/delivery/http.rs:136](../../../portal-rs/crates/atlas/src/delivery/http.rs#L136) · [portal-rs/crates/atlas/src/delivery/http.rs:323](../../../portal-rs/crates/atlas/src/delivery/http.rs#L323) |
| [PUBLIC-11](#public-11) | **DONE** Staff announcement language | important | M | Game: no. Owner: no. | [templates/content/announcements.html:16](../../../portal-rs/templates/content/announcements.html#L16) · [crates/content/src/announcements_staff.rs:139](../../../portal-rs/crates/content/src/announcements_staff.rs#L139) · [crates/content/src/announcements_tests.rs:638](../../../portal-rs/crates/content/src/announcements_tests.rs#L638) |
| [PUBLIC-12](#public-12) | **DONE** Client guidance and setup sign-in labels | important | S | Game: no. Owner: no. | [portal-rs/templates/components/thais-guide.html:41](../../../portal-rs/templates/components/thais-guide.html#L41) · [portal-rs/crates/content/src/pages.rs:322](../../../portal-rs/crates/content/src/pages.rs#L322) · [portal-rs/templates/web/download.html:9](../../../portal-rs/templates/web/download.html#L9) |
| [PUBLIC-13](#public-13) | Unpublished legal and editorial pages look successful | blocker-for-launch | M | Game: no. Owner: yes, approved bilingual launch copy. | [portal-rs/crates/content/src/pages.rs:255](../../../portal-rs/crates/content/src/pages.rs#L255) · [portal-rs/crates/content/src/pages.rs:278](../../../portal-rs/crates/content/src/pages.rs#L278) · [portal-rs/crates/content/src/pages/legal.rs:47](../../../portal-rs/crates/content/src/pages/legal.rs#L47) · [deploy/oracle/README.md:409](../../../deploy/oracle/README.md#L409) |
| [PUBLIC-14](#public-14) | **DONE** Cookie policy in the footer | important | S | Game: no. Owner: no. | [portal-rs/crates/content/src/navigation.rs:51](../../../portal-rs/crates/content/src/navigation.rs#L51) · [portal-rs/templates/components/thais-footer.html:69](../../../portal-rs/templates/components/thais-footer.html#L69) |
| [PUBLIC-15](#public-15) | Legal edition links for previously accepted versions | important | M | Game: no. Owner: yes, retention and public edition policy. | [portal-rs/crates/content/src/pages.rs:140](../../../portal-rs/crates/content/src/pages.rs#L140) · [portal-rs/crates/content/src/pages.rs:255](../../../portal-rs/crates/content/src/pages.rs#L255) · [portal-rs/crates/content/src/pages/staff.rs:50](../../../portal-rs/crates/content/src/pages/staff.rs#L50) |
| [PUBLIC-16](#public-16) | Setup guide has competing owners and lacks support detail | important | M | Game: yes, supported systems and launcher workflow. Owner: no. | [portal-rs/crates/content/src/pages.rs:124](../../../portal-rs/crates/content/src/pages.rs#L124) · [portal-rs/crates/downloads/src/http.rs:21](../../../portal-rs/crates/downloads/src/http.rs#L21) · [portal-rs/crates/web/src/entry_points.rs:21](../../../portal-rs/crates/web/src/entry_points.rs#L21) · [portal-rs/migrations/20261124120002_gap_25_onboarding_pages.sql:4](../../../portal-rs/migrations/20261124120002_gap_25_onboarding_pages.sql#L4) · [portal-rs/templates/pages/start.html:15](../../../portal-rs/templates/pages/start.html#L15) |
| [PUBLIC-17](#public-17) | Download channel detail bypasses the main download view model | important | M | Game: no. Owner: no. | [portal-rs/crates/web/src/entry_points.rs:45](../../../portal-rs/crates/web/src/entry_points.rs#L45) · [portal-rs/crates/web/src/entry_points.rs:121](../../../portal-rs/crates/web/src/entry_points.rs#L121) · [portal-rs/templates/downloads/index.html:17](../../../portal-rs/templates/downloads/index.html#L17) · [portal-rs/templates/web/download.html:15](../../../portal-rs/templates/web/download.html#L15) |
| [PUBLIC-18](#public-18) | Download publication has no artifact readiness gate or live release proof | blocker-for-launch | M | Game: yes, client pinning and install/rotation. Owner: yes, release and storage. | [portal-rs/crates/downloads/src/storage.rs:123](../../../portal-rs/crates/downloads/src/storage.rs#L123) · [portal-rs/crates/downloads/src/storage.rs:195](../../../portal-rs/crates/downloads/src/storage.rs#L195) · [docs/contracts/OTERYN_V2_CLIENT_UPDATE_ORIGIN_CONTRACT.md:28](../../../docs/contracts/OTERYN_V2_CLIENT_UPDATE_ORIGIN_CONTRACT.md#L28) · [docs/contracts/OTERYN_V2_CLIENT_UPDATE_ORIGIN_CONTRACT.md:115](../../../docs/contracts/OTERYN_V2_CLIENT_UPDATE_ORIGIN_CONTRACT.md#L115) |
| [PUBLIC-19](#public-19) | Download staff publication documentation lags the browser path | important | S | Game: no. Owner: no. | [portal-rs/docs/FLAG_BOUNDARY.md:84](../../../portal-rs/docs/FLAG_BOUNDARY.md#L84) · [portal-rs/crates/downloads/src/admin.rs:14](../../../portal-rs/crates/downloads/src/admin.rs#L14) · [portal-rs/crates/admin/src/downloads.rs:71](../../../portal-rs/crates/admin/src/downloads.rs#L71) |
| [PUBLIC-20](#public-20) | **DONE** News preview with a cover and section | important | M | Game: no. Owner: no. | [portal-rs/crates/content/src/news.rs:452](../../../portal-rs/crates/content/src/news.rs#L452) · [portal-rs/crates/content/src/news.rs:585](../../../portal-rs/crates/content/src/news.rs#L585) |
| [PUBLIC-21](#public-21) | **DONE** Localized, responsive news covers | important | M | Game: no. Owner: no. | [portal-rs/crates/content/src/media.rs:1024](../../../portal-rs/crates/content/src/media.rs#L1024) · [portal-rs/crates/content/src/media.rs:1179](../../../portal-rs/crates/content/src/media.rs#L1179) · [portal-rs/templates/content/news_article.html:5](../../../portal-rs/templates/content/news_article.html#L5) |
| [PUBLIC-22](#public-22) | News and announcement workflows lack independent review and richer authoring | nice-to-have | L | Game: no. Owner: yes, editorial workflow. | [portal-rs/crates/content/src/news.rs:237](../../../portal-rs/crates/content/src/news.rs#L237) · [portal-rs/crates/content/src/news.rs:367](../../../portal-rs/crates/content/src/news.rs#L367) · [portal-rs/crates/content/src/announcements_staff.rs:42](../../../portal-rs/crates/content/src/announcements_staff.rs#L42) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:45](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L45) |
| [PUBLIC-23](#public-23) | Event subscriptions and recurring event management | nice-to-have | L | Game: no for editorial events. Owner: yes, notification preferences. | [portal-rs/crates/content/src/events/web.rs:45](../../../portal-rs/crates/content/src/events/web.rs#L45) · [portal-rs/crates/content/src/events/web.rs:383](../../../portal-rs/crates/content/src/events/web.rs#L383) · [portal-rs/crates/content/src/events/web.rs:446](../../../portal-rs/crates/content/src/events/web.rs#L446) · [portal-rs/templates/events/public.html:17](../../../portal-rs/templates/events/public.html#L17) |
| [PUBLIC-24](#public-24) | Forum search and topic discovery | important | M | Game: no. Owner: no. | DONE · [forum/src/player.rs](../../crates/forum/src/player.rs) · [forum/src/model.rs](../../crates/forum/src/model.rs) |
| [PUBLIC-25](#public-25) | Forum subscription management and personal controls are thin | nice-to-have | M | Game: no. Owner: yes, moderation and notification scope. | [portal-rs/crates/forum/src/player.rs:400](../../../portal-rs/crates/forum/src/player.rs#L400) · [portal-rs/crates/forum/src/player.rs:581](../../../portal-rs/crates/forum/src/player.rs#L581) · [portal-rs/templates/forum/preferences.html:1](../../../portal-rs/templates/forum/preferences.html#L1) |
| [PUBLIC-26](#public-26) | Forum staff board lifecycle and player thread ownership tools | nice-to-have | M | Game: no. Owner: yes, deletion and preservation policy. | [portal-rs/crates/forum/src/staff.rs:71](../../../portal-rs/crates/forum/src/staff.rs#L71) · [portal-rs/crates/forum/src/player.rs:538](../../../portal-rs/crates/forum/src/player.rs#L538) · [portal-rs/templates/forum/thread.html:1](../../../portal-rs/templates/forum/thread.html#L1) |
| [PUBLIC-27](#public-27) | **DONE** Forum staff HTTP coverage | important | M | Game: no. Owner: no. | [crates/forum/src/tests.rs:867](../../../portal-rs/crates/forum/src/tests.rs#L867) · [e2e/specs/forum.spec.mjs:107](../../../portal-rs/e2e/specs/forum.spec.mjs#L107) |
| [PUBLIC-28](#public-28) | Wiki guide taxonomy and reader edition navigation | nice-to-have | M | Game: no. Owner: yes, editorial taxonomy. | [portal-rs/crates/wiki/src/web.rs:53](../../../portal-rs/crates/wiki/src/web.rs#L53) · [portal-rs/crates/wiki/src/web.rs:99](../../../portal-rs/crates/wiki/src/web.rs#L99) · [portal-rs/templates/wiki/index.html:3](../../../portal-rs/templates/wiki/index.html#L3) |
| [PUBLIC-29](#public-29) | Atlas bestiary landing advertises unqualified character and place journeys | important | M | Game: no for navigation. Owner: no. | [portal-rs/crates/atlas/src/navigation.rs:23](../../../portal-rs/crates/atlas/src/navigation.rs#L23) · [portal-rs/templates/bestiary/landing.html:25](../../../portal-rs/templates/bestiary/landing.html#L25) · [portal-rs/templates/bestiary/landing.html:35](../../../portal-rs/templates/bestiary/landing.html#L35) · [portal-rs/crates/atlas/src/bestiary/web.rs:89](../../../portal-rs/crates/atlas/src/bestiary/web.rs#L89) |
| [PUBLIC-30](#public-30) | Upcoming Game raid schedule is a hardcoded unavailable member | important | L | Game: yes. Owner: yes, future schedule disclosure contract. | [portal-rs/crates/community/src/today/http.rs:233](../../../portal-rs/crates/community/src/today/http.rs#L233) · [docs/contracts/OTERYN_V2_WORLD_DAILY_FAMILY_CONTRACT_PROPOSAL.md:85](../../../docs/contracts/OTERYN_V2_WORLD_DAILY_FAMILY_CONTRACT_PROPOSAL.md#L85) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:528](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L528) |
| [PUBLIC-31](#public-31) | Find a character from the leaderboard | important | M | Game: no for links and published-row search. Owner: discovery policy for results outside the published window. | [portal-rs/crates/community/src/rankings.rs:432](../../../portal-rs/crates/community/src/rankings.rs#L432) · [portal-rs/crates/community/src/rankings.rs:462](../../../portal-rs/crates/community/src/rankings.rs#L462) · [portal-rs/templates/pages/rankings.html:43](../../../portal-rs/templates/pages/rankings.html#L43) |
| [PUBLIC-32](#public-32) | Loyalty ranking and character skills links | important | S | Game: no. Owner: no. | DONE · [community/src/rankings.rs](../../crates/community/src/rankings.rs) · [community/src/profiles.rs](../../crates/community/src/profiles.rs) |
| [PUBLIC-33](#public-33) | World, vocation and presence on character profiles | important | M | Game: no for existing facts. Owner: no. | DONE · [community/src/profiles.rs](../../crates/community/src/profiles.rs) · [community/src/online.rs](../../crates/community/src/online.rs) |
| [PUBLIC-34](#public-34) | Profile house association and participation time authority | important | L | Game: yes if new public activity is wanted. Owner: yes for any contract change. | [portal-rs/crates/community/src/profiles.rs:601](../../../portal-rs/crates/community/src/profiles.rs#L601) · [portal-rs/crates/community/src/profiles_details.rs:240](../../../portal-rs/crates/community/src/profiles_details.rs#L240) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:916](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L916) · [docs/contracts/OTERYN_V2_PUBLIC_GAME_FAMILIES_EXTENSION_CONTRACT_PROPOSAL.md:21](../../../docs/contracts/OTERYN_V2_PUBLIC_GAME_FAMILIES_EXTENSION_CONTRACT_PROPOSAL.md#L21) |
| [PUBLIC-35](#public-35) | Housing catalogue filters and browsing | important | M | Game: no. Owner: no. | DONE · [community/src/houses.rs](../../crates/community/src/houses.rs) · [community/src/houses_tests.rs](../../crates/community/src/houses_tests.rs) |
| [PUBLIC-36](#public-36) | Language switching with validated page state | important | M | Game: no. Owner: no. | DONE · [community/src/houses.rs](../../crates/community/src/houses.rs) · [community/src/rankings.rs](../../crates/community/src/rankings.rs) · [forum/src/view.rs](../../crates/forum/src/view.rs) · [wiki/src/web.rs](../../crates/wiki/src/web.rs) |
| [PUBLIC-37](#public-37) | “All” search excludes world entries and characters | important | M | Game: no. Owner: no. | [portal-rs/templates/search/index.html:5](../../../portal-rs/templates/search/index.html#L5) · [portal-rs/crates/web/src/search.rs:235](../../../portal-rs/crates/web/src/search.rs#L235) · [portal-rs/crates/web/src/search.sql:1](../../../portal-rs/crates/web/src/search.sql#L1) |
| [PUBLIC-38](#public-38) | SEO omits rendered public surfaces and structured page data | important | L | Game: no for metadata. Owner: yes, indexing choices for forum and game data. | [portal-rs/bin/oteryn-portal/src/main.rs:295](../../../portal-rs/bin/oteryn-portal/src/main.rs#L295) · [portal-rs/crates/content/src/discovery/public.rs:194](../../../portal-rs/crates/content/src/discovery/public.rs#L194) · [portal-rs/migrations/20261124120007_integration_editorial_discovery_expiry.sql:3](../../../portal-rs/migrations/20261124120007_integration_editorial_discovery_expiry.sql#L3) · [portal-rs/templates/content/discovery-head.html:1](../../../portal-rs/templates/content/discovery-head.html#L1) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:694](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L694) |
| [PUBLIC-39](#public-39) | **DONE** Canonical home addresses | important | S | Game: no. Owner: no. | [portal-rs/crates/web/src/surface.rs:247](../../../portal-rs/crates/web/src/surface.rs#L247) · [portal-rs/templates/pages/home.html:12](../../../portal-rs/templates/pages/home.html#L12) |
| [PUBLIC-40](#public-40) | **DONE** Permanent event aliases | nice-to-have | S | Game: no. Owner: no. | [portal-rs/crates/content/src/events/web.rs:82](../../../portal-rs/crates/content/src/events/web.rs#L82) |
| [PUBLIC-41](#public-41) | News discussion controls lack reader reports and withdrawal | nice-to-have | M | Game: no. Owner: yes, moderation/retention policy. | [portal-rs/crates/content/src/news/discussion/web.rs:43](../../../portal-rs/crates/content/src/news/discussion/web.rs#L43) · [portal-rs/crates/content/src/news/discussion/web.rs:58](../../../portal-rs/crates/content/src/news/discussion/web.rs#L58) · [portal-rs/templates/content/discussion.html:23](../../../portal-rs/templates/content/discussion.html#L23) |
| [PUBLIC-42](#public-42) | Party finder stops at a recruitment board | nice-to-have | L | Game: no for portal coordination. Owner: yes, invitations and contact privacy. | [portal-rs/crates/community/src/party.rs:250](../../../portal-rs/crates/community/src/party.rs#L250) · [portal-rs/crates/community/src/party.rs:267](../../../portal-rs/crates/community/src/party.rs#L267) · [portal-rs/templates/community/party.html:35](../../../portal-rs/templates/community/party.html#L35) |
| [PUBLIC-43](#public-43) | Player-facing release announcements and support context for downloads | nice-to-have | M | Game: yes for version requirements and release notes. Owner: no. | [portal-rs/crates/downloads/src/browser.rs:55](../../../portal-rs/crates/downloads/src/browser.rs#L55) · [portal-rs/templates/downloads/index.html:15](../../../portal-rs/templates/downloads/index.html#L15) · [portal-rs/crates/content/src/news.rs:212](../../../portal-rs/crates/content/src/news.rs#L212) |
| [PUBLIC-44](#public-44) | **DONE** Populated pages at 360 px | important | M | Game: no, fixtures suffice. Owner: no. | [e2e/specs/accessibility-360.mjs:4](../../../portal-rs/e2e/specs/accessibility-360.mjs#L4) · [e2e/specs/forum.spec.mjs:124](../../../portal-rs/e2e/specs/forum.spec.mjs#L124) · [e2e/specs/gap-09.spec.mjs:105](../../../portal-rs/e2e/specs/gap-09.spec.mjs#L105) · [e2e/specs/public.spec.mjs:80](../../../portal-rs/e2e/specs/public.spec.mjs#L80) |
| [PUBLIC-45](#public-45) | Public performance budgets have no release gate | important | M | Game: no. Owner: no. | [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:693](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L693) · [portal-rs/e2e/specs/public.spec.mjs:14](../../../portal-rs/e2e/specs/public.spec.mjs#L14) · [portal-rs/crates/atlas/src/web.rs:249](../../../portal-rs/crates/atlas/src/web.rs#L249) · [portal-rs/crates/wiki/src/entities.rs:338](../../../portal-rs/crates/wiki/src/entities.rs#L338) |
| [PUBLIC-46](#public-46) | Calculator authority differs across tools | important | M | Game: yes, qualified rule values and change provenance. Owner: no. | [portal-rs/crates/wiki/src/calculators/web.rs:45](../../../portal-rs/crates/wiki/src/calculators/web.rs#L45) · [portal-rs/crates/wiki/src/calculators/web.rs:101](../../../portal-rs/crates/wiki/src/calculators/web.rs#L101) · [portal-rs/crates/wiki/src/calculators/mod.rs:87](../../../portal-rs/crates/wiki/src/calculators/mod.rs#L87) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:831](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L831) |
| [PUBLIC-47](#public-47) | **DONE** Announcement banner on home aliases | important | S | Game: no. Owner: no. | [crates/content/src/announcements.rs:334](../../../portal-rs/crates/content/src/announcements.rs#L334) · [crates/web/src/surface.rs:426](../../../portal-rs/crates/web/src/surface.rs#L426) · [crates/content/src/announcements_tests.rs:135](../../../portal-rs/crates/content/src/announcements_tests.rs#L135) |
| [PUBLIC-48](#public-48) | **DONE** World status on Today | important | S | Game: no for the existing status-backed section. Owner: no. | [portal-rs/crates/content/src/today.rs:67](../../../portal-rs/crates/content/src/today.rs#L67) · [portal-rs/bin/oteryn-portal/src/main.rs:581](../../../portal-rs/bin/oteryn-portal/src/main.rs#L581) |
| [PUBLIC-49](#public-49) | Configured Atlas browser qualification still uses refusal/sample paths | important | M | Game: no for fixtures. Owner: no. | [portal-rs/e2e/specs/public-depth-wiki-atlas.spec.mjs:78](../../../portal-rs/e2e/specs/public-depth-wiki-atlas.spec.mjs#L78) · [portal-rs/e2e/COVERAGE.md:34](../../../portal-rs/e2e/COVERAGE.md#L34) · [portal-rs/crates/atlas/src/bestiary/web.rs:89](../../../portal-rs/crates/atlas/src/bestiary/web.rs#L89) · [portal-rs/crates/atlas/src/web_tests.rs:31](../../../portal-rs/crates/atlas/src/web_tests.rs#L31) |
| [PUBLIC-50](#public-50) | Public producer qualification and activation evidence still required | blocker-for-launch | L | Game: yes. Owner: yes, enabled family set and activation. | [docs/contracts/OTERYN_V2_PUBLIC_GAME_FAMILIES_EXTENSION_CONTRACT_PROPOSAL.md:1](../../../docs/contracts/OTERYN_V2_PUBLIC_GAME_FAMILIES_EXTENSION_CONTRACT_PROPOSAL.md#L1) · [docs/contracts/OTERYN_V2_WORLD_DAILY_FAMILY_CONTRACT_PROPOSAL.md:1](../../../docs/contracts/OTERYN_V2_WORLD_DAILY_FAMILY_CONTRACT_PROPOSAL.md#L1) · [portal-rs/docs/FLAG_BOUNDARY.md:123](../../../portal-rs/docs/FLAG_BOUNDARY.md#L123) · [portal-rs/crates/community/tests/rankings.rs:138](../../../portal-rs/crates/community/tests/rankings.rs#L138) · [portal-rs/crates/community/src/ingest.rs:312](../../../portal-rs/crates/community/src/ingest.rs#L312) |
| [PUBLIC-51](#public-51) | Historical · Fresh database migration blocks public route qualification | blocker-for-launch | M | Game: no. Owner: existing migration policy and repair coordination. | [portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql:8](https://github.com/Oteryn/Oteryn-Platform/blob/c55771ec0968cb8965cdd9b7716745838993a65f/portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql#L8) · [portal-rs/migrations/20261130070000_bazaar_reversal_routing.sql:25](https://github.com/Oteryn/Oteryn-Platform/blob/c55771ec0968cb8965cdd9b7716745838993a65f/portal-rs/migrations/20261130070000_bazaar_reversal_routing.sql#L25) · [portal-rs/crates/atlas/src/web_tests.rs:31](../../../portal-rs/crates/atlas/src/web_tests.rs#L31)  · [Current folded migration](../../migrations/20261129190000_integration_wallet_maturity_fixes.sql#L9) |
| [PUBLIC-52](#public-52) | World uptime has incident history and placeholder runtime measurements | important | L | Game: yes, population and ordered uptime evidence. Owner: yes, measurement/maintenance semantics. | [portal-rs/crates/community/src/worlds.rs:279](../../../portal-rs/crates/community/src/worlds.rs#L279) · [portal-rs/crates/community/src/worlds/README.md:41](../../../portal-rs/crates/community/src/worlds/README.md#L41) · [portal-rs/crates/community/src/worlds/uptime.rs:173](../../../portal-rs/crates/community/src/worlds/uptime.rs#L173) · [portal-rs/templates/community/world_uptime.html:25](../../../portal-rs/templates/community/world_uptime.html#L25) |
| [PUBLIC-53](#public-53) | Delivery estimator cannot handle variable drop quantities | important | M | Game: yes, if quantity distribution is not in the accepted evidence. Owner: no. | [portal-rs/crates/atlas/src/delivery.rs:406](../../../portal-rs/crates/atlas/src/delivery.rs#L406) · [portal-rs/crates/atlas/src/delivery/http.rs:398](../../../portal-rs/crates/atlas/src/delivery/http.rs#L398) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:532](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L532) |
| [PUBLIC-54](#public-54) | **DONE** FAQ answer addresses in search | nice-to-have | S | Game: no. Owner: no. | [portal-rs/crates/web/src/search.rs:203](../../../portal-rs/crates/web/src/search.rs#L203) · [portal-rs/crates/content/src/discovery/public.rs:224](../../../portal-rs/crates/content/src/discovery/public.rs#L224) |
| [PUBLIC-55](#public-55) | Public growth rankings omit the planned participation-time leaderboard | important | L | Game: yes if approved. Owner: yes, public exposure agreement. | [portal-rs/crates/stats/src/rankings_online.rs:161](../../../portal-rs/crates/stats/src/rankings_online.rs#L161) · [portal-rs/crates/community/src/privacy.md:46](../../../portal-rs/crates/community/src/privacy.md#L46) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:827](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L827) · [docs/contracts/OTERYN_V2_PUBLIC_GAME_FAMILIES_EXTENSION_CONTRACT_PROPOSAL.md:30](../../../docs/contracts/OTERYN_V2_PUBLIC_GAME_FAMILIES_EXTENSION_CONTRACT_PROPOSAL.md#L30) |
| [PUBLIC-56](#public-56) | Unprefixed ranking and Atlas entries | important | S | Game: no. Owner: no. | DONE · [web/src/redirects.rs](../../crates/web/src/redirects.rs) · [community/src/rankings.rs](../../crates/community/src/rankings.rs) · [atlas/src/web.rs](../../crates/atlas/src/web.rs) |

# Public portal gap audit

Base **c55771ec0968cb8965cdd9b7716745838993a65f**. Scope covers the seven public crates, production templates, and adjacent router, world, static-asset and test code where it decides public behavior. Effort is relative to Platform delivery. Launch blockers include prerequisite launch qualification. Findings that require a new product decision are marked in the table.

The audit follows the production router into the handler, storage/read model and rendered view. It checks configured adapters and default-off modes, as well as tests that use fixtures or call the domain directly. Accepted revisions govern exposure. In particular, public G-4 equipment, outfit and earned achievements and speculative G-12 future raids do not belong to the accepted public payload. The owner retired legacy migration and cutover. Existing editorial publication/revisions, RSS/changelog, iCal/timezones, forum moderation, live public-projector guards, offline TUF verification and private Atlas map report moderation informed the audit.

The Fluent check compared IDs in PL/EN resources and literal callers against their loaded bundle. The paired files matched by ID. PUBLIC-12 records the updated callers for the two labels missing at audit time. Locale rendering and switch behavior yielded additional findings.

PostgreSQL verification used a disposable 18.6 instance and a configured `PORTAL_TEST_DATABASE_URL` with Rust 1.97.0. The Atlas run reached the database and reported 41 passed and four failed. Those four failed during migration setup (PUBLIC-51). The existing browser cases were inspected for coverage.

## Details

### PUBLIC-01

**Game release to Atlas tile publication.** The tile builder is a library. The viewer expects pre-existing floor manifests under the active commit directory and returns 503 when they are missing. Absent production builder caller, checked with `rg -n 'atlas::tiles::build|tiles::build|world.import|world-import' portal-rs deploy` and by reading the binary's command dispatch and world panel publish path. The qualified catalogue ingest is a separate path. Wire an authorized worker in `bin/oteryn-portal/src/` and `crates/world/` to prepare and verify the tile generation through `crates/atlas/src/tiles.rs` from the pinned release. Publish matching catalogue and asset pointers after verification, retain a usable previous release, and exercise missing inputs, corrupt inputs, activation and rollback.

### PUBLIC-02

**Sprite generation and wiki thumbnails.** The sprite helper has no production generator caller (`rg -n 'sprites::generate' portal-rs deploy` found instructions only). Delivery can display a pre-built, verified mapped sprite. Wiki detail has no sprite field, and Atlas NPCs are drawn as dots. Bind authorized appearance requests to the same release as world entities, schedule generation in `crates/world/src/sprites/` and the release worker, then resolve verified thumbnails in `crates/wiki/src/entities.rs`, `templates/wiki/entity.html` and `crates/atlas/`. Test missing, mismatched and invalid art, with text available independently.

### PUBLIC-03

**Wiki entity pages omit world relations and type-specific facts.** The detail model iterates ten numeric fields and appends one editorial guide and an optional map link. It has no linked loot table, drop sources, NPC shop or quest relationships, quest steps/rewards, ability requirements or area relationships alongside the authorized entity. Build family-specific public view models in `crates/wiki/src/entities.rs` and `templates/wiki/` using the selected world snapshot and visibility-checked relations. Distinguish unknown from confirmed empty groups, and test mixed completeness and visibility changes.

### PUBLIC-04

**Wiki places is unavailable outside sample mode.** The mounted configuration installs an unconditional 503 source outside explicit testing sample mode. Samples omit XP/h, profit/h, points and completion time. The entry is advertised independently of readiness. Implement the T87 source in `crates/wiki/src/places/` and a qualified aggregate adapter in `crates/playerdata/src/places*`, with delayed thresholds, editorial descriptions and party-size distinctions. Check permissions before tying in shared reports. Exercise release-mode success, suppression and malformed filters, and drive navigation from readiness.

### PUBLIC-05

**Bestiary and boss character map has no configured progress source.** The binary installs Unavailable even with the flag enabled. The map algorithm and synthetic source tests cover points, cooldowns and recommendations, yet a character selection cannot reach those results in serve mode. Adapt the owned journal cut and level in `crates/playerdata/` and `crates/atlas/src/bestiary/` to the active visible definitions and qualified pace cohorts. Recheck ownership after load, and test cross-account, transferred, stale, incomplete and successful snapshots through the configured route.

### PUBLIC-06

**Atlas discovery is NPC-only.** The viewer ranks localized NPC name and entity key only. The planned search classes for creatures, towns, places, teleporters, houses and quest areas, area/subarea layer and NPC service badges have no viewer inputs. Extend `crates/atlas/src/web.rs` with a versioned, visibility-filtered spatial index, surface available types and role labels in `templates/atlas/` and `static/atlas/viewer.js`, and test omitted hidden or incomplete records and locale ranking.

### PUBLIC-07

**Atlas spawn labels and game-version share URLs are incomplete.** The ordinary viewer URL updater writes coordinates and zoom but never adds the active publication if the user opened the base page, so copying that URL can resolve on a different world release. Spawn clustering and explicit point links exist, but the spawn overlay draws text and generic symbols, and the NPC list displays raw keys. In `static/atlas/viewer.js`, preserve the publication in both URL formats, and use approved localized names and optional sprite metadata from `crates/atlas/src/web.rs` and `spawns.rs`. Exercise plain-entry copy/reopen across a version switch and with missing art.

### PUBLIC-08

**Atlas and wiki links ignore the effective publication gates.** The base map emits NPC links with the wiki flag off, and the wiki may read the independent native catalogue selector while Atlas and delivery read WorldStore. A visible marker or wiki map CTA can lead to a 404 or a mismatched release even when enabled. Pass effective destination readiness and publication identity into both view models in `crates/atlas/` and `crates/wiki/src/entities.rs`. Test public, hidden, disabled and divergent selectors before rendering entity and coordinate links.

### PUBLIC-09

**Atlas phone drawers and fallback map affordances.** The control row wraps and keyboard pan/zoom buttons exist. The base map and spawn list remain vertically stacked, the canvas disables touch scrolling across a 60vh region, and the planned phone drawers are absent. The floor select and marker list are empty before JavaScript, and fullscreen is created only after the spawn-label request succeeds. Keep keyboard and touch alternatives in `templates/atlas/` and `static/atlas/viewer.{js,css}`. Provide a useful server-rendered floor or waypoint fallback, move fullscreen to the base viewer, and test 360px, touch escape and focus restoration.

### PUBLIC-10

**Delivery map status and stylesheet on degraded paths.** The disabled view links to CSS that is mounted only when enabled. A saturated semaphore returns a title-only 503, while any failed calculation or task join is a 404 with an unavailable message. Keep a stable stylesheet and translate the existing typed errors in `crates/atlas/src/delivery/http.rs` to invalid input, missing publication/entity and temporary inability. Add content and HTTP assertions for disabled, busy, invalid, missing and successful responses.

### PUBLIC-11

**DONE. Staff announcement language.** The editor already localized headings, controls, instructions and validation. The list now translates publication states and uses the Polish title when available, marking English fallback titles. Both preview links use the staff language. Translation fields declare their own language. Explicit PL/EN choices survive list navigation, submission and redirect. Browser preferences still apply without an override.

### PUBLIC-12

**DONE. Client guidance and setup sign-in labels.** The home guide and the portal start page use the shared client guidance when downloads are off. Setup already uses the translated sign-in label. The fallback download page explains when there is no release.

### PUBLIC-13

**Unpublished legal and editorial pages look successful.** The launch database starts empty and built-in legal editions are restricted to local/testing. Route and footer wiring alone therefore proves no real terms, privacy or cookie edition. Reserved slugs such as terms, rules and server information also return HTTP 200 when the qualifying edition is missing, including when Polish falls out of review after an English change. Publish the owner-approved pair through the existing workflow, qualify both routes on a disposable release candidate, and give missing legal/rules/server content explicit unavailable status in `crates/content/src/pages.rs` and `templates/pages/editorial.html`. Preserve the useful Support fallback and the existing editorial noindex guard.

### PUBLIC-14

**DONE. Cookie policy in the footer.** The legal links include a keyboard-accessible cookie policy in both languages. The existing legal renderer shows the localized unpublished notice until an edition is available.

### PUBLIC-15

**Legal edition links for previously accepted versions.** The public routes resolve the current edition only, while revision history is under staff routes. Absent edition lookup, checked with `rg -n 'legal.*(archive|edition)|cookie' portal-rs/crates/content/src/pages.rs portal-rs/templates/account/register* portal-rs/templates/components/*footer*` and the public route inventory. Provide stable version/effective-date links and an approved historical archive in `crates/content/src/pages/` and `templates/pages/`. Publish only approved historical legal versions and test withdrawn, unknown and partially translated pairs.

### PUBLIC-16

**Setup guide has competing owners and lacks support detail.** In serve, static PL/EN CMS start routes take precedence over the download module's parameterized start route. The onboarding migration seeds the CMS edition; that page already includes the shared setup steps. If the edition is missing, the static handler returns the generic reserved-page response and hides the built-in setup guide. Neither setup variant provides OS-specific minimum requirements, installer walkthroughs or checksumming commands. Establish one `/start` composition in `crates/content/src/pages.rs`, `crates/downloads/` and `templates/downloads/`, preserving the editable introduction and verified live data. Include current supported OS/arch, installation and recovery instructions and test fresh DB, publication and flag combinations.

### PUBLIC-17

**Download channel detail bypasses the main download view model.** The canonical download page links to stable/beta details implemented in Web through a second SQL reader and package URL builder. Those pages omit size, digest and the per-package redirect, and unavailable responses are bare statuses before shell handling. Unify the localized channel and OS URLs in `crates/downloads/src/{browser,http,storage}.rs`, call the same current release read, and keep existing URLs via tested aliases. Assert revocation, expiry, empty channel behavior and exact package link/metadata consistency across all entry points.

### PUBLIC-18

**Download publication has no artifact readiness gate or live release proof.** The publisher verifies the supplied metadata and policy offline, then activates database pointers. The contract requires immutable packages to be staged first and explicitly leaves real root provisioning, origins and actual client proof as release gates. Add a release qualification step in `crates/downloads/` and the deploy runbook that verifies the signed object inventory on the approved storage origin before activation. Record first install, update, sequential rotation and unavailable-object behavior for each enabled channel. Keep private signing keys outside Platform.

### PUBLIC-19

**Download staff publication documentation lags the browser path.** The flag table says “Publish command only”. Serve merges a guarded browser publisher that reaches the same verified release store. Update the [flag boundary inventory](../FLAG_BOUNDARY.md) and its check inventory if needed, documenting both surfaces, exact staff and flag requirements, and bundle boundaries. Add or retain exact disabled/no-write and session/RBAC cases for the browser route.

### PUBLIC-20

**DONE. News preview with a cover and section.** Staff preview uses the article template with the selected edition and section. Attached covers require media permission and use staff URLs. The preview checks the saved news revision and image integrity and omits public links.

### PUBLIC-21

**DONE. Localized, responsive news covers.** Media editors can set a Polish description and mark either edition decorative. Polish falls back to the existing description. Articles include both dimensions and offer the verified thumbnail and full image when their widths differ. Both public variants require a current publication.

### PUBLIC-22

**News and announcement workflows lack independent review and richer authoring.** News and announcements have CRUD/publication revisions, scheduling, previews and translation checks. The handlers expose no first-class submit/approve/return review queue for a separate editor and the news public body is escaped plain text with line breaks and one hero. Add native review transitions and sanitized rich content blocks in `crates/content/src/{news,announcements_staff}.rs` and `templates/admin/news/` and `templates/content/`, with stale-source checks, explicit publication permissions and migration-safe rendering of existing copy.

### PUBLIC-23

**Event subscriptions and recurring event management.** The events calendar, timezone controls and iCal exports are already wired. Absent RSVP, recurrence and reminder workflow, checked with `rg -n -i 'rsvp|recurrence|rrule|remind|subscribe' portal-rs/crates/content/src/events portal-rs/templates/events` and inspection of the public and staff route/form inputs. Add editorial occurrence series, optional attendance and a reminder preference through `crates/content/src/events/`, `templates/events/`, `templates/admin/events/` and the notification outbox. Cover reschedules, cancellations and timezone changes.

### PUBLIC-24

**DONE. Forum search and topic discovery.** The public and staff forums offer search, recent topics and topics without replies. A single query limits matches, snippets and reply counts to readable boards and visible posts. All three views use the site search rate limit, 20 topics per page and at most 1,000 pages.

### PUBLIC-25

**Forum subscription management and personal controls are thin.** Subscription is toggled per thread and preferences expose email/handle. Absent consolidated followed topics, bookmarks, mute, mentions or reactions, checked with `rg -n -i 'bookmark|reaction|mute|mention|subscription' portal-rs/crates/forum portal-rs/templates/forum` then the player routes, templates and schema. Add subscription management first in `crates/forum/src/` and `templates/forum/`; add preferences and opt-in notifications for further engagement if approved. Exclude revoked/restricted topics and cover per-user controls and private-board transitions.

### PUBLIC-26

**Forum staff board lifecycle and player thread ownership tools.** Staff can pin, lock, move, restore and moderate posts. Boards have create/edit but no archive lifecycle, and a player cannot rename or withdraw their own thread through the player action match. Add owner-authorized thread management and reversible staff archival in `crates/forum/src/{staff,player,model}.rs` and `templates/forum/`. Preserve moderation evidence, enforce version checks and define effects on replies and subscribers.

### PUBLIC-27

**DONE. Forum staff HTTP coverage.** The browser already exercised successful board edits, moves and restores. The staff router test now checks those actions with signed-in roles, invalid and unrelated IDs, role refusals, competing moves and repeated submissions. It checks the resulting versions, visibility and audit counts. Browser cases also submit invalid forms before the corresponding successful changes.

### PUBLIC-28

**Wiki guide taxonomy and reader edition navigation.** Guide browsing is a paginated flat list/search. The entity catalogue's filters are separate, and the archive/revision routes belong to staff. Absent public guide categories/TOC/related guides, checked with `rg -n -i 'category|categories|toc|table.of.contents|related|revision' portal-rs/templates/wiki portal-rs/crates/wiki/src/{domain,web,repository}.rs` and the query/template. Add curated categories, section anchors and related links at published revision boundaries in `crates/wiki/` and `templates/wiki/`. Bind language navigation to stored PL/EN slug pairs.

### PUBLIC-29

**Atlas bestiary landing advertises unqualified character and place journeys.** The shell always offers the bestiary entry. The landing has a useful signed-out or disabled state, but when enabled it offers account-owned character links with no configured result source and a places CTA that reaches a production 503. In `crates/atlas/src/bestiary/web.rs`, `templates/bestiary/` and module navigation, expose availability beside each next action and omit unusable directory choices until their source can serve. Verify disabled, signed-out and enabled-unqualified navigation before adding qualified success cases.

### PUBLIC-30

**Upcoming Game raid schedule is a hardcoded unavailable member.** Today has a G-12 consumer and widget for real boosts/history and qualified raid occurrences. Future slots are excluded by the accepted G-12 revision and the API always emits upcoming_raids unavailable. To meet the broader plan, agree a separate future-slot producer and visibility classification, then add the optional section and coverage in `crates/community/src/today/` and `templates/today/`. Preserve the accepted occurrence-only behavior in the existing contract.

### PUBLIC-31

**Find a character from the leaderboard.** The ranking renders names as text cells and has category/world/vocation filters and pagination, with no jump-to-character or profile CTA. Add profile links using the same current privacy decision and the safe segment helper, plus a bounded name/rank locator over the authorized snapshot in `crates/community/src/rankings.rs` and `templates/pages/rankings.html`. Preserve producer rank/ties and exercise hidden, unknown and escaped names.

### PUBLIC-32

**DONE. Loyalty ranking and character skills links.** When badges and public rankings are enabled, the category selector offers loyalty for a registered world. The profile links to skills when the character permits sharing and the serving route has current skills for that world. Each destination rechecks its own data.

### PUBLIC-33

**DONE. World, vocation and presence on character profiles.** Profiles use registered world names and translated vocation labels. Current presence requires a shared status preference, matching name ownership and a fresh online roster. Missing evidence shows as unavailable. The page makes no claim about play time or last login.

### PUBLIC-34

**Profile house association and participation time authority.** The profile has a conditional house slot, but default details assembly only handles guild, skills and deaths. Accepted G-4 includes public houses but removed the activity family and makes equipment/outfit/achievements owner-only. Add an authorized house linkage from current public evidence with independent visibility checks in `crates/community/src/{profiles_details,houses}.rs`. Resolve the D11 public last-login and online-time conflict with the owner and Game before exposing any new activity field.

### PUBLIC-35

**DONE. Housing catalogue filters and browsing.** Players can narrow the catalogue by town, area range, vacancy or auction. Combined and filtered listings use the public sort key to move between 50-house pages. Existing world-only page links still work. Each page checks the publication and privacy again. Published towns take precedence over areas, with entity keys breaking ties. World registry outages preserve the requested destination while unknown worlds return 404.

### PUBLIC-36

**DONE. Language switching with validated page state.** House links keep the world, detail or filters and page. Rankings retain the selected category, world, vocation and page. Forum links keep the page, search and view, plus validated quote and report selections. The existing wiki handler uses the published translation slug or falls back to the wiki home page.

### PUBLIC-37

**“All” search excludes world entries and characters.** The UI labels the empty kind “All”; the handler invokes world and character providers only when those kinds are selected, otherwise it queries just editorial rows. The current scope is misleading even when all configured providers are healthy. Implement a bounded grouped search in `crates/web/src/search.rs` and `templates/search/`, or explicitly label and explain the editorial scope. Exercise mixed availability, hidden candidates and deterministic paging.

### PUBLIC-38

**SEO omits rendered public surfaces and structured page data.** Robots, sitemap paging and editorial detail metadata already exist. The binary registers home only, and the dynamic view covers pages/news/events/announcements, excludes getting-started and includes no wiki publication. Stable hub URLs and indexable wiki guides are absent from the current sitemap and most public pages have no canonical head entries. Structured data is absent in the applicable templates (`rg -n 'application/ld\+json|schema.org' portal-rs/templates portal-rs/crates/{content,ui,web,forum,wiki}`). Extend `crates/web/src/seo.rs`, `crates/content/src/discovery/`, `crates/wiki/` and per-page templates with explicit origin, actual PL/EN availability, publication timestamps and Article/Event/Breadcrumb metadata. Keep private and unqualified data outside the index and assert URL resolution in the merged app.

### PUBLIC-39

**DONE. Canonical home addresses.** Both spellings of each localized home name the slash form on the configured public origin and link to both language versions. The root keeps its existing cookie and browser language negotiation.

### PUBLIC-40

**DONE. Permanent event aliases.** The archive and published event aliases return 301 with a localized destination. Valid pagination, translated slugs and the existing publication checks still apply.

### PUBLIC-41

**News discussion controls lack reader reports and withdrawal.** The separate news queue reviews submissions and supports editing, but readers have no report action like the forum has and authors cannot withdraw replies. Add owner withdrawal and reader reporting in `crates/content/src/news/discussion/`, `templates/content/` and the existing support report queue. Preserve staff history and public removal behavior, then qualify success, refusal and bad input for each action.

### PUBLIC-42

**Party finder stops at a recruitment board.** T83 listings, filters, expiry, report and moderation are implemented. The route inventory has create/remove and moderation, with no edit, join/application, party capacity or organizer replies. Add optional recruitment state and expiring applications in `crates/community/src/party/` and `templates/community/party.html`. Keep membership private where appropriate and exercise wrong world, duplicate applicant and expiry cases.

### PUBLIC-43

**Player-facing release announcements and support context for downloads.** The client list shows a verified build and signed package metadata. A separate changelog exists, but the download page cannot link the exact release to notes, minimum OS version, package format or known issues. Add a reviewed editorial association keyed by release ID and signed channel in `crates/downloads/` and `crates/content/`; make it visible in `templates/downloads/` without extending package trust to editorial claims. Test absent and stale metadata.

### PUBLIC-44

**DONE. Populated pages at 360 px.** The existing sweep and download checks remain. Polish and English journeys now check WCAG A and AA axe rules and document width at 360 px on an empty forum board, a long post, filtered rankings, unavailable rankings and legal terms. The legal page also exercises forward and reverse focus and keyboard menu controls.

Manual review checklist for both languages, pending a screen-reader run. Record browser, reader, language and result with the Playwright attachments.

- Compare the spoken heading, empty message, post body, table headers and refusal message with the corresponding accessibility snapshots.
- On the terms page, Tab from the skip link through the brand to the menu. Open the menu and World section with Enter. Confirm the reader announces each change and reaches the first link.
- Reverse with Shift+Tab and close each control. Confirm focus remains visible on the menu as shown in the menu-focus screenshot. Check that reading and navigation need no sideways page scrolling.

### PUBLIC-45

**Public performance budgets have no release gate.** Absent measured budget gate, checked with `rg -n 'LCP|150 ms|150ms|30 KB|30KB' portal-rs/e2e .github/workflows portal-rs/crates/{ui,web,atlas}` and the CI/browser coverage. The Atlas entry checks 256 floor candidates per page and sparse wiki filters scan batches; successful empty/fixture response checks establish neither p95 nor LCP. Add repeatable cold/warm public route sampling and mobile throttled browser metrics under `e2e/`, covering the plan's 4G LCP, non-map JS bytes and p95 targets. Use the measured route results to bound work in the owning crates.

### PUBLIC-46

**Calculator authority differs across tools.** Experience and training both have real arithmetic and use configured world references, but require operator-supplied kind/key values and stay unavailable when a qualified release has no corresponding records. Stamina uses fixed source constants and returns no release revision. Wire typed versioned rules through `crates/wiki/src/calculators/` and the world-publication path, and qualify changed/absent/malformed rules, version display and refusal. Keep the implemented pure loot split independent of lookup data.

### PUBLIC-47

**DONE. Announcement banner on home aliases.** The base already redirects / to the negotiated home and uses Content-Language with the shared document language as the banner fallback. The router test now checks both slashless aliases and redirect destinations against conflicting language preferences, published content and an unavailable Polish translation. Banner behavior is unchanged.

### PUBLIC-48

**DONE. World status on Today.** Today uses the same qualified status read as Home. It shows the number of worlds with current data and the player count when available. With no current observations it says “No data” or “Brak danych”. Daily facts remain a separate section.

### PUBLIC-49

**Configured Atlas browser qualification still uses refusal/sample paths.** Router and browser fixture tests cover Atlas overlays and validated requests; the route inventory records 503 as the bestiary character result, and the configured route lacks the source needed for a real owned success. Add an assembled-portal browser scenario in `e2e/specs/` after adapter wiring, using a qualified fixture with a current owner, approved definitions and matching tiles. Assert rendered progress/cooldown, bad input and absent or foreign character behavior through the real linked UI.

### PUBLIC-50

**Public producer qualification and activation evidence still required.** Platform has implemented guarded consumers and privacy/freshness tests. The accepted extensions explicitly separate the wire, consumer tests, producer qualification and production activation. The base highscores ingest remains environment-restricted even with its flag enabled. The audited base supplies fixture and refusal coverage, and the documented qualified production ingest decision and live-source evidence remain pending. Qualify the selected families on a disposable joint release candidate and record live-source success, bad input/wrong purpose, expiry, resync and privacy suppression with the owner and Game; keep evidence and flag expectations in `portal-rs/docs/` and the community/internal test lanes.

### PUBLIC-51

The migration fold resolved this fresh database failure. [Current folded migration](../../migrations/20261129190000_integration_wallet_maturity_fixes.sql#L9).

**Fresh database migration blocks public route qualification.** The exact PG 18.6 test started with a database URL and failed on fresh migrations with SQLSTATE 42704 at revision 20261130070000. The preceding revision drops the named constraint and creates a differently named recovery check. This blocks public test setup and fresh portal deployment even though the DDL belongs to Wallet/Bazaar. Coordinate repair with their owners in the migration lane while preserving applied history, then prove both fresh migration and upgrades from supported prefixes and rerun the public PostgreSQL suites. No existing migration was modified for this audit.

### PUBLIC-52

**World uptime has incident history and placeholder runtime measurements.** The world list/API compute admission readiness with timestamps and emit null population. The uptime detail reads staff incident history and always prints unavailable for status, population and measured uptime. Reuse the existing qualified admission projection where applicable, label its scope, and agree independent aggregate and completeness rules for population/uptime. Implement in `crates/community/src/worlds/` and `templates/community/world_uptime.html`, testing outage, maintenance, partial coverage and authoritative zero.

### PUBLIC-53

**Delivery estimator cannot handle variable drop quantities.** The estimator is wired and tested for a fixed quantity. Drop sources with differing minimum and maximum quantities produce no estimate, even though the page can show their amount range. Add a bounded exact estimator in `crates/atlas/src/delivery/estimate.rs` for an explicitly known quantity law with precision and worst-case tests. Label unsupported distributions in `crates/atlas/src/delivery/http.rs`; supply no assumptions about uniformity absent qualified Game evidence.

### PUBLIC-54

**DONE. FAQ answer addresses in search.** Search now links to the same localized answer as the FAQ index, sitemap and canonical metadata. The existing pages address remains an alias. Publication and translation checks apply to both.

### PUBLIC-55

**Public growth rankings omit the planned participation-time leaderboard.** T67 calls for public time rankings. The existing read returns Unavailable and is separate from the owner-only online interval implementation. Current G-4 language reserves intervals to the owner. If the owners authorize a public derived measurement, implement only that qualified, privacy-filtered aggregate under `crates/stats/src/rankings*` and `templates/stats/rankings/`, with tests for depublication, current owner access and complete/stale source cuts. Keep the present refusal until such a contract exists.

### PUBLIC-56

**DONE. Unprefixed ranking and Atlas entries.** Ranking and Atlas entries redirect to the preferred language after validating the category, coordinates and allowed filters. The Atlas viewer checks map bounds and available zoom levels for the selected publication. Disabled routes stay unavailable.
