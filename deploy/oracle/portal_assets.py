"""Static asset URLs required at the Oracle Portal origin."""

# Keep in sync with REQUIRED_STATIC_ASSETS in the Portal's check-image command.
# This host-side list also works when probing a predecessor binary on rollback.
STATIC_PATHS = (
    '/static/css/tokens.css',
    '/static/css/components.css',
    '/static/css/home.css',
    '/static/thais/shell.css',
    '/static/thais/interior.css',
    '/static/thais/home.css',
    '/static/account/game-login.js',
    '/static/atlas/viewer.js',
    '/static/js/admin-downloads.js',
    '/static/js/journal-reminders.js',
    '/static/passkeys.js',
    '/static/thais/home.js',
)
