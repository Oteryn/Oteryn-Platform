# Oteryn Cookie Notice

**DRAFT - requires legal review**

**Status** — draft (unpublished).

## Who sets these cookies

Oteryn is operated by [OPERATOR NAME/ADDRESS]. For questions, use {{PRIVACY CONTACT}}. This inventory covers cookies set by the portal application on its own host.

- **`__Host-oteryn_session`**. Maintains your browser session, keeps you signed in and supports protection of forms. The portal uses a session-bound form token for CSRF protection. Session cookie. The portal sets neither an expiry date nor a maximum age for the active cookie. Server-side expiry is separate. The defaults are 45 minutes of inactivity and a 24-hour maximum.
- **`__Host-oteryn_mfa_device`**. Recognizes a browser you choose to remember during MFA sign-in, where that option is available. 30 days.
- **`portal_language`**. Remembers the language you select using the portal's language switcher. 365 days.
- **`__Host-oteryn_events_zone`**. Remembers your chosen time zone for the events calendar when you save the preference. 365 days.

The portal sets these cookies with `Secure`, `HttpOnly`, `SameSite=Lax` and `Path=/`. The session cookie is needed for session-dependent functions. The remembered-device, language and calendar preferences are set when you use those options.

## Managing cookies

You can remove or block cookies in your browser. Blocking the session cookie can prevent sign-in and use of protected forms. Removing a preference cookie clears the saved preference from that browser. Stripe's hosted Checkout and Cloudflare's edge services may use cookies under their own settings. The Privacy Policy explains their roles.
